use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::{Duration, Instant};

use clap::{Parser, ValueEnum};
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, ACCEPT_LANGUAGE, AUTHORIZATION, CONTENT_TYPE, USER_AGENT};
use reqwest::{redirect::Policy as RedirectPolicy, Client, StatusCode};
use serde::Serialize;

const DEFAULT_USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// Netflix Originals (globally licensed by Netflix)
const DEFAULT_ORIGINAL_IDS: &[(&str, &str)] = &[
    ("80018499", "Test Patterns"),
    ("80057281", "Stranger Things"),
];

/// Netflix Non-Originals (third-party licensed titles, multiple IDs to avoid regional catalog gaps)
const DEFAULT_NON_ORIGINAL_IDS: &[(&str, &str)] = &[
    ("70143836", "Breaking Bad"),
    ("81280792", "LEGO Ninjago"),
    ("70140425", "Prison Break"),
];

/// Public Disney+ web client key used by BAMGrid device registration GraphQL endpoint
const DISNEY_PUBLIC_CLIENT_TOKEN: &str =
    "ZGlzbmV5JmJyb3dzZXImMS4wLjA.Cu56AgSfBTDag5NiRA81oLHkDZfu5L3CKadnefEAY84";

#[derive(Parser, Debug)]
#[command(
    name = "streaming-service-verification",
    about = "Probe streaming unlock status for Netflix, Disney+, HBO Max, and Amazon Prime Video"
)]
struct Args {
    /// Services to check (comma-separated or repeated). Defaults to all.
    #[arg(short, long, value_enum, value_delimiter = ',', default_values_t = vec![Service::Netflix, Service::Disney, Service::Hbo, Service::Prime])]
    service: Vec<Service>,

    /// Optional proxy URL (e.g. socks5h://127.0.0.1:1080 or http://127.0.0.1:7890).
    /// If omitted, uses direct connection (or system proxy env vars if --use-env-proxy is set).
    #[arg(short, long)]
    proxy: Option<String>,

    /// Respect HTTP_PROXY / HTTPS_PROXY / ALL_PROXY environment variables when --proxy is not passed
    #[arg(long, default_value_t = false)]
    use_env_proxy: bool,

    /// IP family to test: auto, ipv4, ipv6, or both
    #[arg(short = 'f', long, value_enum, default_value_t = IpFamily::Auto)]
    family: IpFamily,

    /// Per-request timeout in seconds
    #[arg(short, long, default_value_t = 10)]
    timeout: u64,

    /// Output result as JSON
    #[arg(long, default_value_t = false)]
    json: bool,

    /// Show per-probe request details
    #[arg(short, long, default_value_t = false)]
    verbose: bool,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
enum Service {
    Netflix,
    Disney,
    Hbo,
    Prime,
}

#[derive(Copy, Clone, Debug, ValueEnum)]
enum IpFamily {
    Auto,
    Ipv4,
    Ipv6,
    Both,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum UnlockStatus {
    FullUnlock,
    OriginalsOnly,
    Unlocked,
    Blocked,
    RegionNotSupported,
    Error,
}

impl UnlockStatus {
    fn label(&self) -> &'static str {
        match self {
            UnlockStatus::FullUnlock => "Full Unlock (Originals + Non-Originals)",
            UnlockStatus::OriginalsOnly => "Originals Only",
            UnlockStatus::Unlocked => "Unlocked",
            UnlockStatus::Blocked => "Blocked (Proxy / IDC Detected or HTTP 403)",
            UnlockStatus::RegionNotSupported => "Region Not Supported / Unavailable",
            UnlockStatus::Error => "Network / Request Error",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct ProbeStep {
    target: String,
    kind: &'static str,
    status_code: Option<u16>,
    region: Option<String>,
    detail: Option<String>,
    latency_ms: u128,
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct ServiceReport {
    service: &'static str,
    status: UnlockStatus,
    region: Option<String>,
    note: Option<String>,
    probes: Vec<ProbeStep>,
}

#[derive(Debug, Clone, Serialize)]
struct StackReport {
    stack: String,
    services: Vec<ServiceReport>,
}

fn build_client(
    proxy: Option<&str>,
    use_env_proxy: bool,
    bind_addr: Option<IpAddr>,
    timeout_secs: u64,
    follow_redirects: bool,
) -> Result<Client, reqwest::Error> {
    let mut headers = HeaderMap::new();
    headers.insert(USER_AGENT, HeaderValue::from_static(DEFAULT_USER_AGENT));
    headers.insert(
        ACCEPT,
        HeaderValue::from_static("text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"),
    );
    headers.insert(ACCEPT_LANGUAGE, HeaderValue::from_static("en-US,en;q=0.9"));

    let redirect_policy = if follow_redirects {
        RedirectPolicy::limited(5)
    } else {
        RedirectPolicy::none()
    };

    let mut builder = Client::builder()
        .default_headers(headers)
        .timeout(Duration::from_secs(timeout_secs))
        .connect_timeout(Duration::from_secs(timeout_secs))
        .redirect(redirect_policy);

    if let Some(proxy_url) = proxy {
        builder = builder.proxy(reqwest::Proxy::all(proxy_url)?);
    } else if !use_env_proxy {
        builder = builder.no_proxy();
    }

    if let Some(addr) = bind_addr {
        builder = builder.local_address(addr);
    }

    builder.build()
}

fn is_iso2(s: &str) -> bool {
    s.len() == 2 && s.chars().all(|c| c.is_ascii_alphabetic())
}

// ============================================================================
// Netflix
// ============================================================================

fn parse_netflix_region_from_location(location: &str) -> Option<String> {
    let path = if let Some(idx) = location.find("netflix.com/") {
        &location[idx + "netflix.com/".len()..]
    } else {
        location.trim_start_matches('/')
    };

    let first_seg = path.split('/').next()?;
    if first_seg.is_empty() || first_seg.eq_ignore_ascii_case("title") {
        return Some("US".to_string());
    }

    let country = first_seg.split('-').next()?;
    if is_iso2(country) {
        return Some(country.to_ascii_uppercase());
    }

    None
}

fn parse_json_iso2_field(body: &str, markers: &[&str]) -> Option<String> {
    for marker in markers {
        if let Some(pos) = body.find(marker) {
            let rest = &body[pos + marker.len()..];
            if let Some(end) = rest.find('"') {
                let code = &rest[..end];
                if is_iso2(code) {
                    return Some(code.to_ascii_uppercase());
                }
            }
        }
    }
    None
}

async fn probe_netflix_title(client: &Client, id: &str, name: &str, kind: &'static str) -> ProbeStep {
    let url = format!("https://www.netflix.com/title/{id}");
    let start = Instant::now();

    match client.get(&url).send().await {
        Ok(resp) => {
            let status = resp.status();
            let mut region = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_netflix_region_from_location);

            let mut final_status = status;

            if status.is_redirection() {
                if let Some(loc) = resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                {
                    let next_url = if loc.starts_with("http://") || loc.starts_with("https://") {
                        loc.to_string()
                    } else {
                        format!("https://www.netflix.com/{}", loc.trim_start_matches('/'))
                    };

                    if let Ok(next_resp) = client.get(&next_url).send().await {
                        final_status = next_resp.status();
                        if region.is_none() && final_status == StatusCode::OK {
                            if let Ok(text) = next_resp.text().await {
                                region = parse_json_iso2_field(
                                    &text,
                                    &[r#""requestCountry":""#, r#""country":""#],
                                );
                            }
                        }
                    }
                }
            } else if status == StatusCode::OK {
                if let Ok(text) = resp.text().await {
                    region = parse_json_iso2_field(
                        &text,
                        &[r#""requestCountry":""#, r#""country":""#],
                    )
                    .or_else(|| Some("US".to_string()));
                } else {
                    region = Some("US".to_string());
                }
            }

            ProbeStep {
                target: format!("{id} ({name})"),
                kind,
                status_code: Some(final_status.as_u16()),
                region,
                detail: None,
                latency_ms: start.elapsed().as_millis(),
                error: None,
            }
        }
        Err(err) => ProbeStep {
            target: format!("{id} ({name})"),
            kind,
            status_code: None,
            region: None,
            detail: None,
            latency_ms: start.elapsed().as_millis(),
            error: Some(err.to_string()),
        },
    }
}

async fn check_netflix(no_redirect_client: &Client) -> ServiceReport {
    let mut probes = Vec::new();
    let mut region: Option<String> = None;

    let mut non_originals_ok = false;
    let mut saw_403 = false;
    let mut saw_any_http = false;

    for &(id, name) in DEFAULT_NON_ORIGINAL_IDS {
        let p = probe_netflix_title(no_redirect_client, id, name, "non_original").await;
        if region.is_none() {
            region = p.region.clone();
        }
        if let Some(code) = p.status_code {
            saw_any_http = true;
            if code == 200 {
                non_originals_ok = true;
            } else if code == 403 {
                saw_403 = true;
            }
        }
        probes.push(p);
        if non_originals_ok || saw_403 {
            break;
        }
    }

    let mut originals_ok = non_originals_ok;
    if !non_originals_ok && !saw_403 {
        for &(id, name) in DEFAULT_ORIGINAL_IDS {
            let p = probe_netflix_title(no_redirect_client, id, name, "original").await;
            if region.is_none() {
                region = p.region.clone();
            }
            if let Some(code) = p.status_code {
                saw_any_http = true;
                if code == 200 {
                    originals_ok = true;
                } else if code == 403 {
                    saw_403 = true;
                }
            }
            probes.push(p);
            if originals_ok || saw_403 {
                break;
            }
        }
    }

    let status = if non_originals_ok {
        UnlockStatus::FullUnlock
    } else if originals_ok {
        UnlockStatus::OriginalsOnly
    } else if saw_403 {
        UnlockStatus::Blocked
    } else if saw_any_http {
        UnlockStatus::RegionNotSupported
    } else {
        UnlockStatus::Error
    };

    ServiceReport {
        service: "Netflix",
        status,
        region,
        note: None,
        probes,
    }
}

// ============================================================================
// Disney+
// ============================================================================

async fn check_disney(redirect_client: &Client) -> ServiceReport {
    let mut probes = Vec::new();
    let mut region: Option<String> = None;

    // Step 1: Home page check (extract physical-location header / WAF status)
    let home_start = Instant::now();
    let mut home_blocked = false;
    let mut home_unavailable = false;

    match redirect_client.get("https://www.disneyplus.com/").send().await {
        Ok(resp) => {
            let status = resp.status();
            let final_url = resp.url().as_str().to_string();
            let phys_loc = resp
                .headers()
                .get("physical-location")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.trim().to_ascii_uppercase())
                .filter(|s| is_iso2(s));

            if region.is_none() {
                region = phys_loc.clone();
            }

            if status == StatusCode::FORBIDDEN {
                home_blocked = true;
            } else if final_url.contains("unavailable") || final_url.contains("preview") {
                home_unavailable = true;
            }

            probes.push(ProbeStep {
                target: "https://www.disneyplus.com/".to_string(),
                kind: "home",
                status_code: Some(status.as_u16()),
                region: phys_loc,
                detail: Some(format!("final_url={final_url}")),
                latency_ms: home_start.elapsed().as_millis(),
                error: None,
            });
        }
        Err(err) => {
            probes.push(ProbeStep {
                target: "https://www.disneyplus.com/".to_string(),
                kind: "home",
                status_code: None,
                region: None,
                detail: None,
                latency_ms: home_start.elapsed().as_millis(),
                error: Some(err.to_string()),
            });
        }
    }

    // Step 2: BAMGrid GraphQL registerDevice check (catches proxy / IDC IP bans)
    let api_url = "https://disney.api.edge.bamgrid.com/graph/v1/device/graphql";
    let payload = serde_json::json!({
        "query": "mutation registerDevice($input: RegisterDeviceInput!) { registerDevice(registerDevice: $input) { grant { grantType assertion } } }",
        "variables": {
            "input": {
                "applicationRuntime": "chrome",
                "attributes": {
                    "browserName": "chrome",
                    "browserVersion": "131.0.0",
                    "manufacturer": "microsoft",
                    "model": null,
                    "operatingSystem": "windows",
                    "operatingSystemVersion": "10.0"
                },
                "deviceFamily": "browser",
                "deviceLanguage": "en",
                "deviceProfile": "macosx"
            }
        }
    });

    let api_start = Instant::now();
    let api_result = redirect_client
        .post(api_url)
        .header(CONTENT_TYPE, "application/json")
        .header(AUTHORIZATION, DISNEY_PUBLIC_CLIENT_TOKEN)
        .body(payload.to_string())
        .send()
        .await;

    let mut status = UnlockStatus::Error;
    let mut note: Option<String> = None;

    match api_result {
        Ok(resp) => {
            let code = resp.status();
            let body = resp.text().await.unwrap_or_default();
            let lower = body.to_ascii_lowercase();

            let detail = if code == StatusCode::FORBIDDEN {
                status = UnlockStatus::Blocked;
                Some("HTTP 403 from BAMGrid".to_string())
            } else if lower.contains("forbidden location")
                || lower.contains("forbidden-location")
                || lower.contains("unauthorized.client")
            {
                status = UnlockStatus::Blocked;
                note = Some("BAMGrid rejected IP (Forbidden location)".to_string());
                Some("Forbidden location".to_string())
            } else if body.contains("\"assertion\"") && !body.contains("\"grant\":null") {
                status = if home_unavailable {
                    UnlockStatus::RegionNotSupported
                } else {
                    UnlockStatus::Unlocked
                };
                Some("registerDevice grant issued".to_string())
            } else if home_blocked {
                status = UnlockStatus::Blocked;
                Some("Blocked on home page".to_string())
            } else if home_unavailable {
                status = UnlockStatus::RegionNotSupported;
                Some("Unavailable in region".to_string())
            } else {
                status = UnlockStatus::Error;
                Some(format!("unexpected response: {}", &body[..body.len().min(120)]))
            };

            probes.push(ProbeStep {
                target: api_url.to_string(),
                kind: "bamgrid_api",
                status_code: Some(code.as_u16()),
                region: region.clone(),
                detail,
                latency_ms: api_start.elapsed().as_millis(),
                error: None,
            });
        }
        Err(err) => {
            if home_blocked {
                status = UnlockStatus::Blocked;
            }
            probes.push(ProbeStep {
                target: api_url.to_string(),
                kind: "bamgrid_api",
                status_code: None,
                region: None,
                detail: None,
                latency_ms: api_start.elapsed().as_millis(),
                error: Some(err.to_string()),
            });
        }
    }

    ServiceReport {
        service: "Disney+",
        status,
        region,
        note,
        probes,
    }
}

// ============================================================================
// HBO Max / Max
// ============================================================================

fn parse_country_from_set_cookie(headers: &HeaderMap) -> Option<String> {
    for val in headers.get_all(reqwest::header::SET_COOKIE) {
        if let Ok(s) = val.to_str() {
            if let Some(rest) = s.strip_prefix("countryCode=") {
                let code = rest.split(';').next().unwrap_or("").trim();
                if is_iso2(code) {
                    return Some(code.to_ascii_uppercase());
                }
            }
        }
    }
    None
}

async fn check_hbo(redirect_client: &Client) -> ServiceReport {
    let url = "https://www.max.com/";
    let start = Instant::now();

    match redirect_client.get(url).send().await {
        Ok(resp) => {
            let code = resp.status();
            let final_url = resp.url().as_str().to_string();
            let region = parse_country_from_set_cookie(resp.headers());
            let body = resp.text().await.unwrap_or_default();
            let lower = body.to_ascii_lowercase();

            let (status, detail) = if code == StatusCode::FORBIDDEN {
                (UnlockStatus::Blocked, "HTTP 403 (WAF blocked)".to_string())
            } else if final_url.contains("geo-availability")
                || lower.contains("not available in your region")
                || lower.contains("is not available in your area")
            {
                (
                    UnlockStatus::RegionNotSupported,
                    format!("geo-restricted ({final_url})"),
                )
            } else if code == StatusCode::OK {
                (UnlockStatus::Unlocked, format!("final_url={final_url}"))
            } else {
                (UnlockStatus::Error, format!("HTTP {}", code.as_u16()))
            };

            ServiceReport {
                service: "HBO Max",
                status,
                region: region.clone(),
                note: Some("Web/geo check only; playback-level proxy check requires login".to_string()),
                probes: vec![ProbeStep {
                    target: url.to_string(),
                    kind: "home",
                    status_code: Some(code.as_u16()),
                    region,
                    detail: Some(detail),
                    latency_ms: start.elapsed().as_millis(),
                    error: None,
                }],
            }
        }
        Err(err) => ServiceReport {
            service: "HBO Max",
            status: UnlockStatus::Error,
            region: None,
            note: None,
            probes: vec![ProbeStep {
                target: url.to_string(),
                kind: "home",
                status_code: None,
                region: None,
                detail: None,
                latency_ms: start.elapsed().as_millis(),
                error: Some(err.to_string()),
            }],
        },
    }
}

// ============================================================================
// Amazon Prime Video
// ============================================================================

async fn check_prime(redirect_client: &Client) -> ServiceReport {
    let url = "https://www.primevideo.com/";
    let start = Instant::now();

    match redirect_client.get(url).send().await {
        Ok(resp) => {
            let code = resp.status();
            let body = resp.text().await.unwrap_or_default();
            let lower = body.to_ascii_lowercase();

            let region = parse_json_iso2_field(&body, &[r#""currentTerritory":""#]);

            let (status, detail) = if code == StatusCode::FORBIDDEN || code == StatusCode::SERVICE_UNAVAILABLE {
                (UnlockStatus::Blocked, format!("HTTP {}", code.as_u16()))
            } else if lower.contains("robot check") || lower.contains("enter the characters you see below") {
                (UnlockStatus::Blocked, "CAPTCHA / Robot Check".to_string())
            } else if region.is_some() {
                (UnlockStatus::Unlocked, "currentTerritory detected".to_string())
            } else if code == StatusCode::OK {
                (UnlockStatus::RegionNotSupported, "no currentTerritory in page".to_string())
            } else {
                (UnlockStatus::Error, format!("HTTP {}", code.as_u16()))
            };

            ServiceReport {
                service: "Prime Video",
                status,
                region: region.clone(),
                note: Some("Catalog/region check only; playback VPN detection requires login".to_string()),
                probes: vec![ProbeStep {
                    target: url.to_string(),
                    kind: "home",
                    status_code: Some(code.as_u16()),
                    region,
                    detail: Some(detail),
                    latency_ms: start.elapsed().as_millis(),
                    error: None,
                }],
            }
        }
        Err(err) => ServiceReport {
            service: "Prime Video",
            status: UnlockStatus::Error,
            region: None,
            note: None,
            probes: vec![ProbeStep {
                target: url.to_string(),
                kind: "home",
                status_code: None,
                region: None,
                detail: None,
                latency_ms: start.elapsed().as_millis(),
                error: Some(err.to_string()),
            }],
        },
    }
}

// ============================================================================
// Runner & Output
// ============================================================================

async fn run_stack(
    stack_name: &str,
    services: &[Service],
    proxy: Option<&str>,
    use_env_proxy: bool,
    bind_addr: Option<IpAddr>,
    timeout_secs: u64,
) -> StackReport {
    let no_redirect_client = match build_client(proxy, use_env_proxy, bind_addr, timeout_secs, false) {
        Ok(c) => c,
        Err(e) => {
            return StackReport {
                stack: stack_name.to_string(),
                services: vec![ServiceReport {
                    service: "init",
                    status: UnlockStatus::Error,
                    region: None,
                    note: Some(e.to_string()),
                    probes: vec![],
                }],
            };
        }
    };

    let redirect_client = match build_client(proxy, use_env_proxy, bind_addr, timeout_secs, true) {
        Ok(c) => c,
        Err(e) => {
            return StackReport {
                stack: stack_name.to_string(),
                services: vec![ServiceReport {
                    service: "init",
                    status: UnlockStatus::Error,
                    region: None,
                    note: Some(e.to_string()),
                    probes: vec![],
                }],
            };
        }
    };

    // Run selected services concurrently
    let mut handles = Vec::with_capacity(services.len());
    for &svc in services {
        let c_no_redir = no_redirect_client.clone();
        let c_redir = redirect_client.clone();
        handles.push(tokio::spawn(async move {
            match svc {
                Service::Netflix => check_netflix(&c_no_redir).await,
                Service::Disney => check_disney(&c_redir).await,
                Service::Hbo => check_hbo(&c_redir).await,
                Service::Prime => check_prime(&c_redir).await,
            }
        }));
    }

    let mut reports = Vec::with_capacity(handles.len());
    for h in handles {
        if let Ok(r) = h.await {
            reports.push(r);
        }
    }

    StackReport {
        stack: stack_name.to_string(),
        services: reports,
    }
}

fn print_report(report: &StackReport, verbose: bool) {
    println!("[{}]", report.stack);
    for svc in &report.services {
        println!(
            "  {:<12}: {} (Region: {})",
            svc.service,
            svc.status.label(),
            svc.region.as_deref().unwrap_or("Unknown")
        );
        if verbose {
            if let Some(note) = &svc.note {
                println!("    note: {note}");
            }
            for p in &svc.probes {
                match (p.status_code, &p.error) {
                    (Some(code), _) => println!(
                        "    - [{}] {} -> HTTP {} | region={} | {}ms{}",
                        p.kind,
                        p.target,
                        code,
                        p.region.as_deref().unwrap_or("-"),
                        p.latency_ms,
                        p.detail
                            .as_deref()
                            .map(|d| format!(" | {d}"))
                            .unwrap_or_default()
                    ),
                    (None, Some(err)) => println!(
                        "    - [{}] {} -> ERR: {} | {}ms",
                        p.kind, p.target, err, p.latency_ms
                    ),
                    _ => {}
                }
            }
        }
    }
}

#[tokio::main]
async fn main() {
    let args = Args::parse();

    let stacks: Vec<(&str, Option<IpAddr>)> = match args.family {
        IpFamily::Auto => vec![("auto", None)],
        IpFamily::Ipv4 => vec![("ipv4", Some(IpAddr::V4(Ipv4Addr::UNSPECIFIED)))],
        IpFamily::Ipv6 => vec![("ipv6", Some(IpAddr::V6(Ipv6Addr::UNSPECIFIED)))],
        IpFamily::Both => vec![
            ("ipv4", Some(IpAddr::V4(Ipv4Addr::UNSPECIFIED))),
            ("ipv6", Some(IpAddr::V6(Ipv6Addr::UNSPECIFIED))),
        ],
    };

    let mut reports = Vec::with_capacity(stacks.len());
    for (name, bind_addr) in stacks {
        let report = run_stack(
            name,
            &args.service,
            args.proxy.as_deref(),
            args.use_env_proxy,
            bind_addr,
            args.timeout,
        )
        .await;
        reports.push(report);
    }

    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&reports).expect("failed to serialize report")
        );
    } else {
        for (i, report) in reports.iter().enumerate() {
            if i > 0 {
                println!();
            }
            print_report(report, args.verbose);
        }
    }
}
