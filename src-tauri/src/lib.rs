//! The app shell: exposes the engine to the UI as commands and events. The tray and
//! window live in `desktop`, global shortcuts in `shortcuts`, the Android VPN in `android`.

#[cfg(target_os = "android")]
mod android;
mod backup;
#[cfg(desktop)]
mod desktop;
mod i18n;
mod links;
mod logfile;
#[cfg(windows)]
mod networks;
mod receive;
mod import;
#[cfg(desktop)]
mod shortcuts;
mod updates;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use kova_core::CoreKind;
use kova_engine::cores::CoreStatus;
use kova_engine::engine::{LiveConnectionsSnapshot, ProfilePatch};
use kova_engine::mihomo_api::ProxySnapshot;
use kova_engine::store::{Profile, Settings};
use kova_engine::{Engine, Error, Event, NodeDetails, NodeView, Status};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, RunEvent, State};

use crate::i18n::tr;

type Eng<'a> = State<'a, Arc<Engine>>;
type R<T> = Result<T, Error>;

/// Keep what shows outside the window (the desktop tray) in step with a change.
fn refresh_ui(app: &AppHandle) {
    #[cfg(desktop)]
    desktop::refresh_tray(app);
    #[cfg(not(desktop))]
    let _ = app;
}

/// Connect: on Android through the system VPN, elsewhere directly.
async fn start(app: &AppHandle, engine: &Arc<Engine>) -> R<()> {
    #[cfg(target_os = "android")]
    return android::connect(app, engine).await;
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        engine.start().await
    }
}

async fn stop(app: &AppHandle, engine: &Arc<Engine>) -> R<()> {
    #[cfg(target_os = "android")]
    return android::disconnect(app, engine).await;
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        engine.stop().await
    }
}

// ---------------------------------------------------------------------------- commands

#[derive(Serialize)]
struct Snapshot {
    status: Status,
    settings: Settings,
    profiles: Vec<Profile>,
    data_dir: String,
}

#[tauri::command]
fn get_state(engine: Eng) -> Snapshot {
    Snapshot { status: engine.status(), settings: engine.settings(), profiles: engine.profiles(), data_dir: engine.paths.root.display().to_string() }
}

/// The system's display language, for the "Match system" language setting.
#[tauri::command]
fn system_language() -> String {
    i18n::system_language()
}

/// The operating system ("windows", "android", ...), so the UI can leave out what
/// doesn't exist there.
#[tauri::command]
fn platform() -> &'static str {
    std::env::consts::OS
}

#[tauri::command]
fn learned_sites(engine: Eng) -> Vec<kova_core::smart::Learned> {
    engine.learned_sites()
}

#[tauri::command]
async fn forget_learned(engine: Eng<'_>, domain: String) -> R<()> {
    engine.forget_learned(&domain).await
}

#[tauri::command]
async fn keep_learned(app: AppHandle, engine: Eng<'_>, domain: String) -> R<Settings> {
    engine.keep_learned(&domain).await?;
    refresh_ui(&app);
    Ok(engine.settings())
}

#[tauri::command]
async fn clear_learned(engine: Eng<'_>) -> R<()> {
    engine.clear_learned().await
}

#[tauri::command]
fn smart_suggestions(engine: Eng) -> Vec<kova_engine::smart::ShownSuggestion> {
    engine.smart_suggestions()
}

#[tauri::command]
async fn accept_suggestion(app: AppHandle, engine: Eng<'_>, domain: String) -> R<Settings> {
    engine.accept_suggestion(&domain).await?;
    refresh_ui(&app);
    Ok(engine.settings())
}

#[tauri::command]
fn dismiss_suggestion(engine: Eng, domain: String) {
    engine.dismiss_suggestion(&domain);
}

/// What kind of device: `{ tv, camera }`. Only Android has TVs and cameras Kova uses.
#[tauri::command]
async fn device_info(app: AppHandle) -> serde_json::Value {
    #[cfg(target_os = "android")]
    if let Ok(v) = android::device(&app).await {
        return v;
    }
    let _ = app;
    serde_json::json!({ "tv": false, "camera": false })
}

/// Why isn't it working? Step by step; see `kova_engine::diag`.
#[tauri::command]
async fn diagnose(engine: Eng<'_>) -> R<Vec<kova_engine::diag::Check>> {
    Ok(engine.diagnose().await)
}

#[tauri::command]
async fn privacy_check(engine: Eng<'_>) -> R<Vec<kova_engine::diag::Check>> {
    Ok(engine.privacy_check().await)
}

#[derive(Serialize)]
struct Speeds {
    through_kova: Option<f64>,
    direct: Option<f64>,
}

#[tauri::command]
async fn speed_test(engine: Eng<'_>) -> R<Speeds> {
    let (through_kova, direct) = engine.speed_test().await;
    Ok(Speeds { through_kova, direct })
}

/// This device's address on the local network, for sharing the proxy.
#[tauri::command]
fn lan_address() -> Option<String> {
    receive::lan_ip().map(|ip| ip.to_string())
}

/// Serve the "add from another device" page; see `receive`.
#[tauri::command]
async fn receive_start(app: AppHandle, engine: Eng<'_>) -> R<receive::Receiving> {
    let ru = i18n::lang(&engine.settings()) == i18n::Lang::Ru;
    receive::start(app, engine.inner().clone(), ru).await
}

#[tauri::command]
fn receive_stop(id: String) {
    receive::stop(Some(&id));
}

#[tauri::command]
async fn receive_finish(engine: Eng<'_>, session: String, id: String, allow_authorities: bool) -> R<Profile> {
    let import = receive::take_consent(&session, &id)?;
    engine.finish_profile_import(import, allow_authorities).await
}

/// Android: the installed apps, for choosing which go through the VPN.
#[tauri::command]
async fn vpn_apps(app: AppHandle) -> R<serde_json::Value> {
    #[cfg(target_os = "android")]
    return android::apps(&app).await;
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        Err(Error::Other("Only on Android".into()))
    }
}

/// Android: open the system's VPN settings (always-on VPN).
#[tauri::command]
async fn open_vpn_settings(app: AppHandle) -> R<()> {
    #[cfg(target_os = "android")]
    return android::open_vpn_settings(&app).await;
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        Err(Error::Other("Only on Android".into()))
    }
}

#[tauri::command]
async fn connect(app: AppHandle, engine: Eng<'_>) -> R<()> {
    start(&app, engine.inner()).await
}

#[tauri::command]
async fn disconnect(app: AppHandle, engine: Eng<'_>) -> R<()> {
    // The user's own disconnect: on the desktop direct connections may be kept. Quitting
    // and the rest use `stop`.
    #[cfg(desktop)]
    {
        let _ = app;
        engine.disconnect().await
    }
    #[cfg(not(desktop))]
    stop(&app, engine.inner()).await
}

#[tauri::command]
async fn save_settings(app: AppHandle, engine: Eng<'_>, settings: Settings) -> R<Settings> {
    engine.update_settings(settings).await?;
    refresh_ui(&app);
    Ok(engine.settings())
}

#[tauri::command]
async fn add_profile(engine: Eng<'_>, input: String, name: Option<String>) -> R<Profile> {
    engine.add_profile(&input, name.filter(|n| !n.trim().is_empty())).await
}

#[tauri::command]
async fn update_profile(engine: Eng<'_>, id: String) -> R<Profile> {
    engine.update_profile(&id).await
}

#[tauri::command]
async fn update_all_profiles(engine: Eng<'_>) -> R<Vec<(String, String)>> {
    Ok(engine.update_all().await)
}

#[tauri::command]
async fn remove_profile(engine: Eng<'_>, id: String) -> R<()> {
    engine.remove_profile(&id).await
}

/// Stars are saved on their own, not with the settings, so a settings save that is refused
/// or still waiting never takes a star with it.
#[tauri::command]
async fn set_favorites(engine: Eng<'_>, favorites: Vec<String>) -> R<Vec<String>> {
    engine.set_favorites(favorites).await
}

#[tauri::command]
async fn set_active_profile(engine: Eng<'_>, id: String) -> R<()> {
    engine.set_active_profile(&id).await
}

#[tauri::command]
async fn edit_profile(engine: Eng<'_>, id: String, patch: serde_json::Value) -> R<Profile> {
    let patch: ProfilePatch = serde_json::from_value(patch).map_err(|e| Error::Other(e.to_string()))?;
    engine.edit_profile(&id, patch).await
}

#[tauri::command]
fn get_profile_content(engine: Eng, id: String, for_share: Option<bool>) -> R<String> {
    if for_share == Some(true) { engine.profile_content_for_share(&id) } else { engine.profile_content(&id) }
}

#[tauri::command]
async fn save_profile_content(engine: Eng<'_>, id: String, text: String) -> R<()> {
    engine.save_profile_content(&id, &text).await
}

#[tauri::command]
async fn profile_nodes(engine: Eng<'_>, id: String) -> R<Vec<NodeView>> {
    // Checking every saved outbound can be expensive on large subscriptions.
    let engine = engine.inner().clone();
    tokio::task::spawn_blocking(move || engine.profile_nodes(&id)).await.map_err(|e| Error::Other(e.to_string()))?
}

#[tauri::command]
fn rule_servers(engine: Eng) -> R<kova_core::rule_target::ServerTargets> {
    engine.rule_servers()
}

#[derive(Serialize)]
struct NodeDetailsWithChecks {
    #[serde(flatten)]
    details: NodeDetails,
    can_diagnose: bool,
    can_test_udp: bool,
}

#[tauri::command]
async fn node_details(engine: Eng<'_>, id: String, name: String) -> R<NodeDetailsWithChecks> {
    let engine = engine.inner().clone();
    let (details, can_diagnose, can_test_udp) = tokio::task::spawn_blocking(move || engine.node_details_with_checks(&id, &name))
        .await.map_err(|e| Error::Other(e.to_string()))??;
    Ok(NodeDetailsWithChecks { details, can_diagnose, can_test_udp })
}

#[tauri::command]
async fn diagnose_node(engine: Eng<'_>, profile_id: String, name: String) -> R<kova_engine::NodeDiagnosis> {
    Ok(engine.diagnose_node(&profile_id, &name).await)
}

#[tauri::command]
async fn test_node_speeds(engine: Eng<'_>, profile_id: String, names: Vec<String>, run_id: String) -> R<kova_engine::engine::SpeedBatch> {
    Ok(engine.test_node_speeds(&profile_id, names, run_id).await)
}

#[tauri::command]
fn cancel_node_speeds(engine: Eng, run_id: String) {
    engine.cancel_node_speeds(&run_id);
}

#[tauri::command]
async fn test_node_udp(engine: Eng<'_>, id: String, name: String) -> R<kova_engine::udp_probe::UdpTest> {
    engine.test_node_udp(&id, &name).await
}

#[tauri::command]
async fn get_proxies(engine: Eng<'_>) -> R<ProxySnapshot> {
    engine.proxies().await
}

#[tauri::command]
async fn select_proxy(app: AppHandle, engine: Eng<'_>, group: String, name: String) -> R<()> {
    engine.select(&group, &name).await?;
    refresh_ui(&app);
    Ok(())
}

#[tauri::command]
async fn check_quality(engine: Eng<'_>) -> R<kova_engine::quality::Quality> {
    engine.check_quality().await
}

#[tauri::command]
async fn test_delays(engine: Eng<'_>, names: Option<Vec<String>>) -> R<HashMap<String, Option<u32>>> {
    engine.test_delays(names).await
}

#[tauri::command]
async fn get_traffic_history(engine: Eng<'_>) -> R<kova_engine::engine::TrafficHistoryReport> {
    engine.traffic_history().await
}

#[tauri::command]
async fn delete_traffic_history(engine: Eng<'_>) -> R<()> {
    engine.delete_traffic_history().await
}

#[tauri::command]
async fn get_connections(engine: Eng<'_>) -> R<LiveConnectionsSnapshot> {
    engine.live_connections().await
}

#[tauri::command]
async fn close_connection(engine: Eng<'_>, id: String) -> R<()> {
    engine.close_connection(&id).await
}

#[tauri::command]
async fn close_all_connections(engine: Eng<'_>) -> R<()> {
    engine.close_all_connections().await
}

#[tauri::command]
async fn core_status(engine: Eng<'_>, check_latest: bool) -> R<Vec<CoreStatus>> {
    Ok(engine.core_status(check_latest).await)
}

#[tauri::command]
async fn install_core(app: AppHandle, engine: Eng<'_>, core: CoreKind) -> R<String> {
    let tag = engine.install_core(core).await?;
    let _ = app.emit("cores-changed", ());
    Ok(tag)
}

#[derive(Serialize)]
struct ServiceView {
    /// The platform has a Kova service at all.
    supported: bool,
    installed: bool,
    running: bool,
    /// Installed and stopped as it should be: Kova starts it when it needs it.
    ready: bool,
    version: Option<String>,
    app_version: String,
    core_version: Option<String>,
    /// The service is a different build from this app (compared by executable hash, so
    /// same-version rebuilds count too).
    outdated: bool,
    /// The installed service's Mihomo is missing or differs from the installer bundle.
    core_outdated: bool,
}

#[tauri::command]
async fn service_status(app: AppHandle) -> ServiceView {
    let app_version = env!("CARGO_PKG_VERSION").to_string();
    #[cfg(windows)]
    let _ = &app;
    #[cfg(windows)]
    {
        // Looking never starts the service: it is started when something needs it.
        let (state, core_outdated) = tokio::task::spawn_blocking(|| {
            let state = kova_service::query();
            (state, state.is_some() && kova_service::core_outdated())
        }).await.unwrap_or_default();
        let hello = kova_engine::service::hello().await;
        let ready = hello.is_none() && state == Some(false) && tokio::task::spawn_blocking(kova_engine::service::may_start).await.unwrap_or(false);
        let own = tokio::task::spawn_blocking(kova_engine::service::own_exe_sha256).await.ok().flatten();
        // A stopped one can't be asked: its program, which anyone may read, is hashed.
        let theirs = match &hello {
            Some(h) => h.exe_sha256.clone(),
            None if ready => tokio::task::spawn_blocking(|| kova_engine::service::file_sha256(&kova_service::installed_binary())).await.ok().flatten(),
            None => None,
        };
        let outdated = match (theirs, own) {
            (Some(theirs), Some(ours)) => theirs != ours,
            // A service too old to report its hash is outdated by definition.
            (None, _) => hello.is_some(),
            _ => false,
        };
        ServiceView {
            supported: true,
            installed: state.is_some(),
            running: hello.is_some(),
            ready,
            version: hello.as_ref().and_then(|h| h.version.clone()),
            app_version,
            core_version: hello.and_then(|h| h.core_version),
            outdated,
            core_outdated,
        }
    }
    #[cfg(target_os = "linux")]
    {
        let ours = kova_engine::cores::binary_path(&app.state::<Arc<Engine>>().paths.cores_dir(), kova_core::CoreKind::Mihomo);
        let granted = kova_engine::tun_linux::granted().is_some();
        let outdated = tokio::task::spawn_blocking(move || kova_engine::tun_linux::outdated(&ours)).await.unwrap_or(false);
        ServiceView { supported: true, installed: granted, running: granted, ready: false, version: None, app_version, core_version: None, outdated, core_outdated: false }
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = &app;
        ServiceView { supported: false, installed: false, running: false, ready: false, version: None, app_version, core_version: None, outdated: false, core_outdated: false }
    }
}

/// Run `--service-install` / `--service-uninstall` elevated (one UAC prompt) and return
/// its exit code.
#[cfg(windows)]
async fn elevated_code(arg: &'static str) -> R<i32> {
    tokio::task::spawn_blocking(move || kova_service::run_elevated(arg)).await.map_err(|e| Error::Other(e.to_string()))?.map_err(Error::Other)
}

#[cfg(windows)]
fn exit_ok(code: i32) -> R<()> {
    if code == 0 {
        return Ok(());
    }
    Err(Error::Other(kova_service::describe_exit(code)))
}

#[tauri::command]
async fn service_install(engine: Eng<'_>) -> R<()> {
    #[cfg(not(windows))]
    engine.end_draining().await;
    #[cfg(windows)]
    {
        let code = engine.repair_service(async {
            let code = elevated_code("--service-install").await?;
            // Installed all the same, only not on demand: said once the rest is done.
            if code != kova_service::EXIT_ALWAYS_ON {
                exit_ok(code)?;
            }
            // Wait for a compatible service to accept this app before reconnecting.
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if kova_engine::service::hello().await.is_some_and(|reply| {
                        reply.protocol == Some(kova_engine::service::PROTOCOL_VERSION)
                    }) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            })
            .await
            .map_err(|_| Error::Other("The Kova service did not become ready after setup".into()))?;
            Ok(code)
        }).await?;
        exit_ok(code)
    }
    #[cfg(target_os = "linux")]
    {
        let mihomo = kova_engine::cores::binary_path(&engine.paths.cores_dir(), kova_core::CoreKind::Mihomo);
        tokio::task::spawn_blocking(move || kova_engine::tun_linux::grant(&mihomo)).await.map_err(|e| Error::Other(e.to_string()))??;
        if engine.status().running && engine.settings().core.tun.enabled {
            engine.restart().await?;
        }
        Ok(())
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = engine;
        Err(Error::Other("The Kova service is only available on Windows for now".into()))
    }
}

#[tauri::command]
async fn service_uninstall(engine: Eng<'_>) -> R<()> {
    engine.end_draining().await;
    #[cfg(windows)]
    {
        // Disconnect first if the connection runs inside the service (TUN may even have
        // failed there, so tun_active alone doesn't tell).
        if engine.uses_service().await {
            engine.stop().await?;
        }
        exit_ok(elevated_code("--service-uninstall").await?)
    }
    #[cfg(target_os = "linux")]
    {
        if engine.status().running && engine.settings().core.tun.enabled {
            engine.stop().await?;
        }
        tokio::task::spawn_blocking(kova_engine::tun_linux::revoke).await.map_err(|e| Error::Other(e.to_string()))?
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = engine;
        Ok(())
    }
}

/// Programs running now, for choosing an app to route.
#[tauri::command]
async fn running_programs() -> Vec<String> {
    tokio::task::spawn_blocking(kova_engine::programs::running).await.unwrap_or_default()
}

/// Icons of programs by name (as `running_programs` gives them) and of the .exe files at
/// `paths`, as PNG data URLs; only programs an icon was found for. Off the main thread: the
/// shell can be slow.
#[tauri::command]
async fn program_icons(engine: Eng<'_>, names: Vec<String>, paths: Vec<String>) -> R<std::collections::HashMap<String, String>> {
    let dir = engine.paths.root.join("icons");
    // A failed lookup is just no icons.
    Ok(tokio::task::spawn_blocking(move || kova_engine::icons::lookup(&dir, &names, &paths)).await.unwrap_or_default())
}

#[tauri::command]
fn default_check_sites() -> Vec<kova_engine::sitecheck::Site> {
    kova_engine::sitecheck::default_sites()
}

#[tauri::command]
async fn check_site(engine: Eng<'_>, url: String) -> R<kova_engine::sitecheck::SiteResult> {
    let url = url.trim();
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(Error::Other("Enter an address starting with https://".into()));
    }
    Ok(engine.check_site(url).await)
}

/// "Where does this go?": the rule that takes a domain, an address or a program.
#[tauri::command]
async fn route_of(engine: Eng<'_>, input: String) -> R<kova_engine::RouteAnswer> {
    engine.route_of(&input).await
}

/// How many connections each of the user's own rules took, for the Rules page.
#[tauri::command]
async fn rule_hits(engine: Eng<'_>) -> R<kova_engine::RuleHits> {
    engine.rule_hits().await
}

/// Off the main thread: the first look at the Russian lists reads ~90 MB.
#[tauri::command]
async fn geodata_info(engine: Eng<'_>) -> R<kova_engine::geodata::GeoInfo> {
    let engine = engine.inner().clone();
    tokio::task::spawn_blocking(move || engine.geodata_info()).await.map_err(|e| Error::Other(e.to_string()))
}

#[tauri::command]
async fn update_geodata(engine: Eng<'_>) -> R<kova_engine::geodata::Updated> {
    engine.update_geodata().await
}

#[derive(Serialize, Default)]
struct ExitInfo {
    ip: String,
    country: String,
    country_code: String,
    city: String,
    network: String,
}

/// Public IP as seen through the proxy (or directly when disconnected).
#[tauri::command]
async fn exit_info(engine: Eng<'_>) -> R<ExitInfo> {
    let mut b = kova_engine::fetch::builder().timeout(Duration::from_secs(8));
    b = match engine.proxy_url() {
        Some(p) => b.proxy(reqwest::Proxy::all(p)?),
        None => b.no_proxy(),
    };
    let c = b.build()?;
    // Any failure of the first service (blocked, down, bad answer) falls through to the second.
    let first = match c.get("https://ipwho.is/").send().await {
        Ok(r) => r.json::<serde_json::Value>().await.ok(),
        Err(_) => None,
    };
    if let Some(v) = first
        && v["success"].as_bool() == Some(true) {
            let s = |k: &str| v[k].as_str().unwrap_or_default().to_string();
            let net = format!("AS{} · {}", v["connection"]["asn"].as_u64().unwrap_or(0), v["connection"]["isp"].as_str().unwrap_or_default());
            return Ok(ExitInfo { ip: s("ip"), country: s("country"), country_code: s("country_code"), city: s("city"), network: net });
        }
    let second = async { c.get("https://ipinfo.io/json").send().await?.json::<serde_json::Value>().await };
    let v = second.await.map_err(|e| {
        let mut why = kova_engine::fetch::describe(&e);
        if let Some(n) = kova_engine::fetch::trusted_certificates() {
            why.push_str(&format!(" ({n} trusted certificates on this device)"));
        }
        Error::Other(why)
    })?;
    let s = |k: &str| v[k].as_str().unwrap_or_default().to_string();
    Ok(ExitInfo { ip: s("ip"), country: s("country"), country_code: s("country"), city: s("city"), network: s("org") })
}

#[derive(Serialize)]
struct Crash {
    /// Unix seconds.
    time: i64,
    text: String,
}

/// What the last crash left in the logs folder, for the report.
#[tauri::command]
fn last_crash() -> Option<Crash> {
    logfile::last_crash().map(|(time, text)| Crash { time, text })
}

/// Whether Kova crashed since the window last asked: said once at start.
#[tauri::command]
fn crash_notice() -> bool {
    logfile::crash_is_new()
}

/// Android: ask to be left out of battery saving.
#[tauri::command]
async fn allow_background(app: AppHandle) -> R<()> {
    #[cfg(target_os = "android")]
    return android::allow_background(&app).await;
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        Err(Error::Other("Only on Android".into()))
    }
}

/// Android: the page's background colour, for the area behind the system bars.
#[tauri::command]
async fn set_bar_color(app: AppHandle, color: String) -> R<()> {
    #[cfg(target_os = "android")]
    return android::bar_color(&app, &color).await;
    #[cfg(not(target_os = "android"))]
    {
        let _ = (app, color);
        Err(Error::Other("Only on Android".into()))
    }
}

/// Android: hide or show the status and navigation bars.
#[tauri::command]
async fn set_full_screen(app: AppHandle, on: bool) -> R<()> {
    #[cfg(target_os = "android")]
    return android::full_screen(&app, on).await;
    #[cfg(not(target_os = "android"))]
    {
        let _ = (app, on);
        Err(Error::Other("Only on Android".into()))
    }
}

/// Android: the phone maker's autostart settings.
#[tauri::command]
async fn open_autostart(app: AppHandle) -> R<()> {
    #[cfg(target_os = "android")]
    return android::open_autostart(&app).await;
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        Err(Error::Other("Only on Android".into()))
    }
}

// ---------------------------------------------------------------- look pictures

/// Pictures for the look live here, one per slot: `<slot>-<hash>.<ext>`.
fn look_dir(engine: &Engine) -> std::path::PathBuf {
    engine.paths.root.join("look")
}

/// A slot name: letters, digits and dashes only, so it can't leave the folder.
fn valid_slot(slot: &str) -> bool {
    !slot.is_empty() && slot.len() <= 40 && slot.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// The picture formats a webview shows, told by their first bytes.
fn picture_ext(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        Some("png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("jpg")
    } else if bytes.starts_with(b"GIF8") {
        Some("gif")
    } else if bytes.len() > 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("webp")
    } else {
        None
    }
}

fn remove_slot_pictures(dir: &std::path::Path, slot: &str) {
    let prefix = format!("{slot}-");
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            if let Some((hash, ext)) = e.file_name().to_string_lossy().strip_prefix(&prefix).and_then(|s| s.split_once('.'))
                && hash.len() == 12 && hash.bytes().all(|b| b.is_ascii_hexdigit())
                && matches!(ext, "png" | "jpg" | "gif" | "webp")
            {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

#[test]
fn removing_the_background_keeps_the_phone_picture() {
    let dir = tempfile::tempdir().unwrap();
    let desktop = dir.path().join("app-123456abcdef.png");
    let mobile = dir.path().join("app-phone-123456abcdef.png");
    std::fs::write(&desktop, []).unwrap();
    std::fs::write(&mobile, []).unwrap();
    remove_slot_pictures(dir.path(), "app");
    assert!(!desktop.exists());
    assert!(mobile.exists());
}

/// Keeps a picture for a look slot (the raw bytes, the slot in the `slot` header) in
/// Kova's own folder, so it stays when the original goes. Returns its file name.
#[tauri::command]
fn look_picture_save(engine: Eng<'_>, request: tauri::ipc::Request<'_>) -> R<String> {
    let tauri::ipc::InvokeBody::Raw(bytes) = request.body() else {
        return Err(Error::Other("No picture was sent".into()));
    };
    let slot = request.headers().get("slot").and_then(|v| v.to_str().ok()).unwrap_or_default();
    if !valid_slot(slot) {
        return Err(Error::Other("Unknown place for a picture".into()));
    }
    if bytes.len() > 10 * 1024 * 1024 {
        return Err(Error::Other("That picture is larger than 10 MB".into()));
    }
    let ext = picture_ext(bytes).ok_or_else(|| Error::Other("Use a PNG, JPG, WebP or GIF picture".into()))?;
    let dir = look_dir(&engine);
    std::fs::create_dir_all(&dir)?;
    remove_slot_pictures(&dir, slot);
    // A new name for a new picture, so the interface never shows an old copy.
    let hash = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        bytes.hash(&mut h);
        h.finish()
    };
    let name = format!("{slot}-{:012x}.{ext}", hash & 0xFFFF_FFFF_FFFF);
    std::fs::write(dir.join(&name), bytes)?;
    Ok(name)
}

/// A kept picture's bytes, by the name `look_picture_save` gave it.
#[tauri::command]
fn look_picture(engine: Eng<'_>, name: String) -> R<tauri::ipc::Response> {
    let ok = name.split_once('.').is_some_and(|(stem, ext)| valid_slot(stem) && ["png", "jpg", "gif", "webp"].contains(&ext));
    if !ok {
        return Err(Error::Other("Unknown picture".into()));
    }
    Ok(tauri::ipc::Response::new(std::fs::read(look_dir(&engine).join(name))?))
}

#[tauri::command]
fn look_picture_remove(engine: Eng<'_>, slot: String) -> R<()> {
    if valid_slot(&slot) {
        remove_slot_pictures(&look_dir(&engine), &slot);
    }
    Ok(())
}

/// Whether `path` names a file of one of these kinds. The save dialogs give Kova a path
/// from the window; what Kova writes there is a picture, a theme or a backup, so it
/// only ever writes files named as one: never a program or a script, wherever the path
/// points.
pub(crate) fn has_extension(path: &str, kinds: &[&str]) -> bool {
    std::path::Path::new(path).extension().and_then(|e| e.to_str()).is_some_and(|e| kinds.iter().any(|k| e.eq_ignore_ascii_case(k)))
}

/// Writes a file the user chose a place for in the save dialog (a picture template): the
/// raw bytes, the path percent-encoded in the `path` header.
#[tauri::command]
fn save_chosen_file(request: tauri::ipc::Request<'_>) -> R<()> {
    let tauri::ipc::InvokeBody::Raw(bytes) = request.body() else {
        return Err(Error::Other("Nothing to save".into()));
    };
    let path = request.headers().get("path").and_then(|v| v.to_str().ok()).unwrap_or_default();
    let path = percent_decode(path);
    if path.is_empty() || bytes.len() > 20 * 1024 * 1024 {
        return Err(Error::Other("Nothing to save".into()));
    }
    if !has_extension(&path, &["png"]) || picture_ext(bytes) != Some("png") {
        return Err(Error::Other("Save the picture as a .png file".into()));
    }
    std::fs::write(path, bytes)?;
    Ok(())
}

/// Saves a text file such as a theme: to `path` on the desktop (the window's save dialog
/// picked it), through Android's own picker there. False if the picker was cancelled.
#[tauri::command]
async fn save_text_document(app: AppHandle, path: Option<String>, name: String, text: String) -> R<bool> {
    #[cfg(target_os = "android")]
    {
        let _ = path;
        android::save_document(&app, &name, &text).await
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = (app, name);
        let path = path.ok_or_else(|| Error::Other("Choose where to save it".into()))?;
        if !has_extension(&path, &["kovatheme", "json"]) {
            return Err(Error::Other("Save the theme as a .kovatheme file".into()));
        }
        kova_engine::store::write_atomic(std::path::Path::new(&path), text.as_bytes())?;
        Ok(true)
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Some(v) = std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Why a path may not be read for import, if it may not: the kinds of file the import
/// dialog offers (or none, as some config files have no extension), and on Windows no
/// network share or device path (`\server\share`, `\.\`, `\?\`): merely looking
/// at one makes Windows send the user's network login. The Windows dialog does return
/// such a path when the user browses to Network; it is refused on purpose, and the
/// message says to copy the file to a local folder.
fn import_path_problem(path: &str, windows: bool) -> Option<&'static str> {
    if windows && (path.starts_with("\\\\") || path.starts_with("//")) {
        return Some("Network and device paths can't be imported; copy the file to a local folder first");
    }
    let ext = std::path::Path::new(path).extension().and_then(|e| e.to_str());
    if ext.is_some_and(|e| !["yaml", "yml", "json", "txt", "conf"].iter().any(|k| e.eq_ignore_ascii_case(k))) {
        return Some("Choose a .yaml, .yml, .json, .txt or .conf file, or one without an extension");
    }
    None
}

/// Read a user-chosen config file for import (size-capped). Only a regular file: a pipe or
/// a device (`/dev/zero`) would hang the read or fill the memory. The paths come from the
/// window's own file dialog, which Kova can't see, so only the kind of path is checked.
#[tauri::command]
fn read_text_file(path: String) -> R<String> {
    use std::io::Read as _;
    const LIMIT: u64 = 8 * 1024 * 1024;
    if let Some(problem) = import_path_problem(&path, cfg!(windows)) {
        return Err(Error::Other(problem.into()));
    }
    // Opened first and checked on the open file, so the file can't be swapped in between.
    // On unix without waiting: a pipe with no writer would block the open.
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(&path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(Error::Other("That is not a regular file".into()));
    }
    if meta.len() > LIMIT {
        return Err(Error::Other("That file is larger than 8 MB; it is unlikely to be a config".into()));
    }
    // Capped again while reading, in case the file grows after the check.
    let mut text = String::new();
    file.take(LIMIT + 1).read_to_string(&mut text)?;
    if text.len() as u64 > LIMIT {
        return Err(Error::Other("That file is larger than 8 MB; it is unlikely to be a config".into()));
    }
    Ok(text)
}

#[tauri::command]
fn window_action(app: AppHandle, action: String) {
    #[cfg(desktop)]
    desktop::window_action(&app, &action);
    #[cfg(not(desktop))]
    let _ = (app, action);
}

/// Quit, from the window or the tray: disconnect while the main thread is still free,
/// then exit.
async fn quit_app(app: &AppHandle, engine: &Arc<Engine>) {
    #[cfg(desktop)]
    if limit_exit(engine, ExitReason::Quit) == ExitReason::UpdateRestart {
        return;
    }
    #[cfg(target_os = "android")]
    std::mem::forget(engine.keep_disconnected());
    if let Err(e) = stop(app, engine).await {
        tracing::warn!("could not give the system proxy back on quit: {e}");
    }
    app.exit(0);
}

#[tauri::command]
async fn quit(app: AppHandle, engine: Eng<'_>) -> R<()> {
    quit_app(&app, engine.inner()).await;
    Ok(())
}

// ---------------------------------------------------------------------------- exit limit

/// How long an exit may take before Kova ends anyway.
#[cfg(desktop)]
const EXIT_LIMIT: Duration = Duration::from_secs(10);
/// How long giving the system proxy back may then take. On a Mac this can run
/// networksetup several times for each network service.
#[cfg(desktop)]
const CLEANUP_LIMIT: Duration = Duration::from_secs(if cfg!(target_os = "macos") { 15 } else { 3 });

#[cfg(desktop)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum ExitReason {
    Quit,
    UpdateRestart,
}

/// Run cleanup after the deadline, then end the process even if cleanup stalls.
#[cfg(desktop)]
fn after_limit(limit: Duration, cleanup_limit: Duration, cleanup: impl FnOnce() + Send + 'static, end: impl FnOnce() + Send + 'static) {
    std::thread::spawn(move || {
        std::thread::sleep(limit);
        let (done, wait) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            cleanup();
            let _ = done.send(());
        });
        let _ = wait.recv_timeout(cleanup_limit);
        end();
    });
}

/// End the process where it stands. Not `std::process::exit`: that runs exit handlers and
/// static destructors on this thread while the main thread may be stuck in them. Nothing
/// of the log is lost: each line is written out as it is made.
#[cfg(desktop)]
fn end_at_once() -> ! {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
        // SAFETY: the pseudo handle of this process, which needs no closing.
        unsafe { TerminateProcess(GetCurrentProcess(), 0) };
        // Only reached if Windows refused.
        std::process::abort()
    }
    #[cfg(unix)]
    // SAFETY: ends the process; nothing of it runs afterwards.
    unsafe {
        libc::_exit(0)
    }
}

/// The first exit request sets the shutdown path and arms the watchdog. An update
/// restart has already restored the proxy and cleared the run configs before this point.
#[cfg(desktop)]
fn limit_exit(engine: &Arc<Engine>, reason: ExitReason) -> ExitReason {
    static EXIT_REASON: std::sync::OnceLock<ExitReason> = std::sync::OnceLock::new();
    *EXIT_REASON.get_or_init(|| {
        std::mem::forget(engine.keep_disconnected());
        let engine = engine.clone();
        let cleanup = move || match reason {
            ExitReason::Quit => {
                if let Err(e) = engine.release_for_exit() {
                    tracing::warn!("could not give the system proxy back: {e}");
                }
                tracing::warn!("quitting took too long; ending Kova now");
            }
            ExitReason::UpdateRestart => {
                tracing::warn!("the update was installed but restarting took too long; open Kova again after it closes");
            }
        };
        after_limit(EXIT_LIMIT, CLEANUP_LIMIT, cleanup, || end_at_once());
        reason
    })
}

/// Linux and macOS install in place. Let Tauri release its resources and restart.
#[cfg(all(desktop, not(windows)))]
fn restart_after_update(app: &AppHandle, engine: &Arc<Engine>) {
    if limit_exit(engine, ExitReason::UpdateRestart) == ExitReason::UpdateRestart {
        app.request_restart();
    }
}

// ---------------------------------------------------------------------------- background

async fn background(app: AppHandle, engine: Arc<Engine>) {
    // Cores are required to do anything; fetch any that are missing.
    let l = i18n::lang(&engine.settings());
    for st in engine.core_status(false).await {
        // Shoes is fetched only when a profile needs it (see the engine).
        if st.installed.is_none() && st.core != kova_core::CoreKind::Shoes {
            let name = st.core.label();
            let _ = app.emit("toast", tr(l, "Downloading {}…", &[name]));
            match engine.install_shipped_core(st.core).await {
                Ok(tag) => {
                    let _ = app.emit("toast", tr(l, "{} {} installed", &[name, &tag]));
                }
                Err(e) => {
                    let _ = app.emit("toast", tr(l, "Could not install {}: {}", &[name, &e.to_string()]));
                }
            }
            let _ = app.emit("cores-changed", ());
        }
    }
    let s = engine.settings();
    if s.connect_on_launch && s.active_profile.is_some()
        && let Err(e) = start(&app, &engine).await {
            let _ = app.emit("toast", tr(l, "Could not connect: {}", &[&e.to_string()]));
        }
    // A subscription about to run out is announced a few days ahead, once a day.
    tauri::async_runtime::spawn({
        let (app, engine) = (app.clone(), engine.clone());
        async move {
            loop {
                warn_subscriptions(&app, &engine);
                tokio::time::sleep(Duration::from_secs(24 * 3600)).await;
            }
        }
    });
    // A chosen node that stops answering is swapped for a working one.
    tauri::async_runtime::spawn({
        let (app, engine) = (app.clone(), engine.clone());
        async move {
            use tokio::time::{Instant, sleep_until};

            let mut last = Instant::now();
            loop {
                // Check the option at 40 seconds so enabling it during the
                // original one-minute sleep never costs a whole minute.
                sleep_until(last + Duration::from_secs(40)).await;
                if !engine.settings().core.switch_on_stall {
                    sleep_until(last + Duration::from_secs(60)).await;
                }
                let started = Instant::now();
                if engine.status().running
                    && let Some((from, to)) = engine.check_node().await
                {
                    let l = i18n::lang(&engine.settings());
                    let _ = app.emit("toast", tr(l, "{} stopped answering; switched to {}", &[&from, &to]));
                }
                // Count transfer time towards the period. After suspension or
                // an overrun, skip missed ticks instead of sending a burst.
                last = if engine.settings().core.switch_on_stall && started.elapsed() < Duration::from_secs(40) {
                    started
                } else {
                    Instant::now()
                };
            }
        }
    });
    // Refresh proxy ownership independently of potentially slow node checks.
    #[cfg(desktop)]
    tauri::async_runtime::spawn({
        let (app, engine) = (app.clone(), engine.clone());
        async move {
            loop {
                tokio::time::sleep(Duration::from_secs(10)).await;
                let proxy_engine = engine.clone();
                let lost = tokio::task::spawn_blocking(move || proxy_engine.refresh_system_proxy()).await.unwrap_or(false);
                if lost && !engine.status().tun_active {
                    let l = i18n::lang(&engine.settings());
                    let _ = app.emit("toast", tr(l, "Another program changed the system proxy, so apps no longer go through Kova. Turn System proxy off and on to take it back", &[]));
                }
            }
        }
    });
    // Subscription and routing-data auto-update.
    loop {
        for id in engine.profiles_due() {
            if let Err(e) = engine.update_profile(&id).await {
                tracing::warn!("auto-update of profile {id} failed: {e}");
            }
        }
        if engine.geodata_due()
            && let Err(e) = engine.refresh_geodata_files(false).await {
                tracing::warn!("routing data update failed: {e}");
            }
        tokio::time::sleep(Duration::from_secs(15 * 60)).await;
    }
}

/// Whether the window is on screen (desktop) and the page says it is visible (any
/// platform). While either is false, the per-second traffic and memory figures aren't
/// sent: a window in the tray or an app in the background would only redraw unseen.
static WINDOW_SHOWN: AtomicBool = AtomicBool::new(true);
static PAGE_VISIBLE: AtomicBool = AtomicBool::new(true);

#[cfg_attr(not(desktop), allow(dead_code))]
pub(crate) fn note_window_shown(shown: bool) {
    WINDOW_SHOWN.store(shown, Ordering::Relaxed);
}

#[tauri::command]
fn page_visible(visible: bool) {
    PAGE_VISIBLE.store(visible, Ordering::Relaxed);
}

fn ui_watching() -> bool {
    WINDOW_SHOWN.load(Ordering::Relaxed) && PAGE_VISIBLE.load(Ordering::Relaxed)
}

fn forward_events(app: AppHandle, engine: Arc<Engine>) {
    let mut rx = engine.subscribe();
    tauri::async_runtime::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(ev) => {
                    // The reset on disconnect always goes, so a window shown later has no stale speed.
                    let reset = matches!(ev, Event::Traffic { up: 0, down: 0, up_total: 0, down_total: 0 });
                    if matches!(ev, Event::Traffic { .. } | Event::Memory { .. }) && !reset && !ui_watching() {
                        continue;
                    }
                    // The tray lists the profiles and the servers, and shows the status.
                    let is_status = matches!(ev, Event::Status(_) | Event::Profiles { .. });
                    let _ = app.emit("engine", &ev);
                    if is_status {
                        refresh_ui(&app);
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
    });
}

/// Notify about subscriptions that end within three days or have used 90% of their
/// traffic: as a system notification, so it shows even with Kova in the background.
fn warn_subscriptions(app: &AppHandle, engine: &Arc<Engine>) {
    use tauri_plugin_notification::NotificationExt;
    // Notifications go through Kova's window on Android; without one they wait.
    #[cfg(target_os = "android")]
    if !android::window_open() {
        return;
    }
    let l = i18n::lang(&engine.settings());
    let now = kova_engine::store::now();
    for p in engine.profiles() {
        let Some(u) = p.usage else { continue };
        let left_days = u.expire.map(|e| e.saturating_sub(now) as f64 / 86400.0);
        let text = match left_days {
            Some(d) if d < 0.0 => Some(tr(l, "{} has expired", &[&p.name])),
            Some(d) if d <= 3.0 => Some(tr(l, "{} ends in {} days", &[&p.name, &(d.ceil() as i64).max(1).to_string()])),
            _ if u.total > 0 && u.upload.saturating_add(u.download) as f64 >= u.total as f64 * 0.9 => {
                let pct = (u.upload.saturating_add(u.download) as f64 / u.total as f64 * 100.0).min(100.0) as i64;
                Some(tr(l, "{} has used {}% of its traffic", &[&p.name, &pct.to_string()]))
            }
            _ => None,
        };
        if let Some(text) = text {
            let _ = app.notification().builder().title("Kova").body(&text).show();
        }
    }
}

/// A new install starts with the routing presets for where its user likely is, by the
/// system language: Russian, Chinese and Iranian sites direct where they are local.
fn first_run_presets(engine: &Arc<Engine>) {
    use kova_core::options::Preset;
    let lang = i18n::system_language().to_ascii_lowercase();
    let local = if lang.starts_with("ru") {
        Some(Preset::DirectRu)
    } else if lang.starts_with("zh") {
        Some(Preset::DirectCn)
    } else if lang.starts_with("fa") {
        Some(Preset::DirectIr)
    } else {
        None
    };
    let mut s = engine.settings();
    s.core.presets = local.into_iter().chain([Preset::BlockAds]).collect();
    let engine = engine.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(e) = engine.update_settings(s).await {
            tracing::warn!("could not set the first presets: {e}");
        }
    });
}

// ---------------------------------------------------------------------------- entry

/// `--restore-proxy [data folder]`: give the system proxy back if a Kova that ended
/// without its usual shutdown (Windows shutting down, a crash, ended in Task Manager or
/// by the uninstaller) left it pointing at itself. Kova does this on its next start too;
/// Windows runs it at the next sign-in (see `sysproxy`) and the uninstaller runs it,
/// because Kova may not start again. A Kova that is running and serving the proxy is
/// left alone. `None` without the argument.
///
/// The uninstaller runs as administrator: when that is another account than the one
/// using Kova, this sees the administrator's settings and has nothing to restore.
#[cfg(windows)]
pub fn restore_proxy_cli() -> Option<i32> {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() != Some("--restore-proxy") {
        return None;
    }
    // The folder given, else where Tauri keeps Kova's data on Windows; read only, nothing
    // is created.
    let Some(root) = args.next().map(Into::into).or_else(|| std::env::var_os("KOVA_DATA_DIR")).or_else(|| std::env::var_os("APPDATA").map(|a| std::path::Path::new(&a).join("app.kova.client").into_os_string())) else {
        return Some(0);
    };
    let marker = kova_engine::store::Paths { root: root.into() }.proxy_marker();
    if kova_engine::sysproxy::still_served(&marker) {
        return Some(0);
    }
    Some(match kova_engine::sysproxy::recover(&marker) {
        Ok(_) => 0,
        Err(e) => {
            eprintln!("could not restore the system proxy: {e}");
            1
        }
    })
}

fn when_ready(
    handler: impl Fn(tauri::ipc::Invoke<tauri::Wry>) -> bool,
) -> impl Fn(tauri::ipc::Invoke<tauri::Wry>) -> bool {
    move |invoke| {
        if invoke.message.webview_ref().try_state::<Arc<Engine>>().is_none() {
            invoke.resolver.reject("Kova is not ready");
            return true;
        }
        handler(invoke)
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    {
        use tracing_subscriber::prelude::*;
        // To the console, and to the log file once the data folder is known (`logfile`).
        tracing_subscriber::registry()
            .with(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
            .with(tracing_subscriber::fmt::layer())
            .with(tracing_subscriber::fmt::layer().with_ansi(false).with_writer(|| logfile::Writer))
            .init();
    }

    let builder = tauri::Builder::default();
    #[cfg(desktop)]
    let builder = builder
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| desktop::show_main(app)))
        .plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent, Some(vec!["--minimized"])))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(desktop::window_state())
        .plugin(shortcuts::plugin())
        .on_window_event(|w, e| {
            // Closing the window keeps Kova running in the tray, like other proxy clients.
            match e {
                tauri::WindowEvent::CloseRequested { api, .. } => {
                    let _ = w.hide();
                    note_window_shown(false);
                    api.prevent_close();
                }
                // Minimising and restoring, from the title bar or the taskbar.
                tauri::WindowEvent::Resized(_) => note_window_shown(!w.is_minimized().unwrap_or(false) && w.is_visible().unwrap_or(true)),
                _ => {}
            }
        });
    #[cfg(target_os = "android")]
    let builder = builder.plugin(android::plugin()).plugin(tauri_plugin_barcode_scanner::init());
    let app = builder
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_deep_link::init())
        .setup(|app| {
            let data_override = std::env::var_os("KOVA_DATA_DIR");
            let dir: std::path::PathBuf = data_override.clone().map(Into::into).unwrap_or(app.path().app_data_dir()?);
            // Windows history stays with the device even if the user profile roams.
            let history_dir = if cfg!(windows) && data_override.is_none() {
                app.path().app_local_data_dir().ok()
            } else {
                Some(dir.clone())
            };
            logfile::start(&dir);
            tracing::info!("Kova {} starting", env!("CARGO_PKG_VERSION"));
            let opened = kova_engine::store::Paths::new(&dir).map_err(Error::from).and_then(|paths| {
                let first_run = matches!(paths.settings().try_exists(), Ok(false));
                Engine::new_with_local_data(dir, history_dir).map(|engine| (engine, first_run))
            });
            let (engine, first_run) = match opened {
                Ok(opened) => opened,
                Err(error) => {
                    // Tauri panics on a setup error. Let the event loop show the dialog
                    // and exit without starting any workers or exposing app commands.
                    use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
                    tracing::error!("could not open Kova data: {error}");
                    let message = tr(i18n::lang(&Settings::default()), i18n::STARTUP_ERROR, &[]);
                    let handle = app.handle().clone();
                    app.dialog().message(message).title("Kova").kind(MessageDialogKind::Error)
                        .show(move |_| handle.exit(1));
                    return Ok(());
                }
            };
            if first_run {
                first_run_presets(&engine);
            }
            // Cores and routing data that came with the installer, for a first start
            // where GitHub can't be reached.
            #[cfg(desktop)]
            if let Ok(res) = app.path().resource_dir() {
                let adopted = kova_engine::cores::adopt_bundled(&res.join("cores"), &engine.paths.cores_dir());
                if !adopted.is_empty() {
                    tracing::info!("installed from the installer: {}", adopted.join(", "));
                }
            }
            app.manage(engine.clone());
            #[cfg(windows)]
            networks::setup(app, &engine);
            #[cfg(desktop)]
            desktop::setup(app, &engine)?;
            #[cfg(desktop)]
            shortcuts::setup(app.handle(), &engine.paths.root);
            app.manage(updates::PendingUpdate::default());
            app.manage(backup::Opened::default());
            app.manage(import::Pending::<kova_engine::engine::ProfileConsent>::default());
            links::setup(app);
            let handle = app.handle().clone();
            forward_events(handle.clone(), engine.clone());
            #[cfg(target_os = "android")]
            android::listen_for_actions(handle.clone(), engine.clone());
            tauri::async_runtime::spawn(background(handle, engine));
            Ok(())
        })
        .invoke_handler(when_ready(tauri::generate_handler![
            get_state,
            page_visible,
            #[cfg(desktop)]
            shortcuts::get_shortcuts,
            #[cfg(desktop)]
            shortcuts::set_shortcut,
            #[cfg(desktop)]
            shortcuts::pause_shortcuts,
            links::take_import_link,
            system_language,
            platform,
            updates::check_update,
            vpn_apps,
            open_vpn_settings,
            device_info,
            diagnose,
            privacy_check,
            speed_test,
            lan_address,
            receive_start,
            receive_stop,
            receive_finish,
            updates::install_update,
            learned_sites,
            forget_learned,
            keep_learned,
            clear_learned,
            smart_suggestions,
            accept_suggestion,
            dismiss_suggestion,
            connect,
            disconnect,
            save_settings,
            add_profile,
            import::begin_profile_import,
            import::finish_profile_import,
            import::cancel_profile_import,
            update_profile,
            update_all_profiles,
            remove_profile,
            set_active_profile,
            set_favorites,
            edit_profile,
            get_profile_content,
            save_profile_content,
            profile_nodes,
            rule_servers,
            node_details,
            diagnose_node,
            test_node_speeds,
            cancel_node_speeds,
            test_node_udp,
            get_proxies,
            select_proxy,
            test_delays,
            check_quality,
            look_picture_save,
            look_picture,
            look_picture_remove,
            save_chosen_file,
            save_text_document,
            #[cfg(windows)]
            networks::get_network_rules,
            #[cfg(windows)]
            networks::save_network_rule,
            #[cfg(windows)]
            networks::remove_network_rule,
            get_traffic_history,
            delete_traffic_history,
            get_connections,
            close_connection,
            close_all_connections,
            core_status,
            install_core,
            exit_info,
            read_text_file,
            last_crash,
            crash_notice,
            allow_background,
            open_autostart,
            set_full_screen,
            set_bar_color,
            backup::backup_save,
            backup::backup_open,
            backup::backup_restore,
            backup::backup_cancel,
            backup::pick_text_file,
            geodata_info,
            update_geodata,
            service_status,
            default_check_sites,
            running_programs,
            program_icons,
            check_site,
            route_of,
            rule_hits,
            service_install,
            service_uninstall,
            window_action,
            quit,
        ]))
        .build(tauri::generate_context!())
        .expect("failed to build Kova");

    app.run(|app, e| {
        if app.try_state::<Arc<Engine>>().is_none() {
            #[cfg(target_os = "android")]
            if let RunEvent::Exit = e {
                android::end_process();
            }
            return;
        }
        // Android: the window was closed (swiped away from the recent apps). While
        // connected Kova keeps running without it, as the VPN does; opened again, it gets
        // a new window (`android::reopen_window`).
        #[cfg(target_os = "android")]
        if let RunEvent::ExitRequested { code: None, api, .. } = &e
            && app.state::<Arc<Engine>>().has_tun_fd()
        {
            tracing::info!("window closed; staying connected");
            api.prevent_exit();
            return;
        }
        #[cfg(desktop)]
        if let RunEvent::ExitRequested { .. } = &e {
            // The window-state plugin saves on Exit before our handler runs.
            limit_exit(app.state::<Arc<Engine>>().inner(), ExitReason::Quit);
        }
        if let RunEvent::Exit = e {
            let engine = app.state::<Arc<Engine>>().inner().clone();
            // The update already stopped the engine. Tauri does its own exit cleanup next.
            #[cfg(desktop)]
            if limit_exit(&engine, ExitReason::Quit) == ExitReason::UpdateRestart {
                return;
            }
            // Android: Kova's window was closed while disconnected and Tauri exits with it.
            // Stop the cores and close the interface (in case); the VPN service
            // ends with the process. Then end the process at once: Tauri would call
            // `exit`, which runs the native libraries' cleanup while Android's own threads
            // still use them, and that crashes.
            #[cfg(target_os = "android")]
            {
                let _kept = engine.keep_disconnected();
                tauri::async_runtime::block_on(async {
                    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), engine.stop()).await;
                });
                if let Some(fd) = engine.take_tun_fd() {
                    android::close_fd(fd);
                }
                android::end_process();
            }
            #[cfg(not(target_os = "android"))]
            {
                // Also reached when the windowing system ends the app.
                let app = app.clone();
                tauri::async_runtime::block_on(async move {
                    if let Err(e) = stop(&app, &engine).await {
                        tracing::warn!("could not give the system proxy back on exit: {e}");
                    }
                });
            }
        }
    });
}

#[cfg(all(test, desktop))]
mod exit_tests {
    use super::after_limit;
    use std::sync::mpsc::channel;
    use std::time::Duration;

    #[test]
    fn the_proxy_is_given_back_before_the_process_ends() {
        let (steps, done) = channel();
        let end = steps.clone();
        after_limit(Duration::from_millis(10), Duration::from_secs(5), move || steps.send("cleanup").unwrap(), move || end.send("end").unwrap());
        let next = || done.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!([next(), next()], ["cleanup", "end"]);
    }

    #[test]
    fn a_cleanup_that_hangs_does_not_keep_the_process() {
        let (ended, done) = channel();
        let (_hold, held) = channel::<()>();
        after_limit(
            Duration::from_millis(10),
            Duration::from_millis(50),
            move || {
                let _ = held.recv();
            },
            move || ended.send(()).unwrap(),
        );
        done.recv_timeout(Duration::from_secs(5)).unwrap();
    }
}

#[cfg(test)]
mod look_picture_tests {
    use super::{has_extension, percent_decode, picture_ext, valid_slot};

    #[test]
    fn saved_files_are_named_as_what_they_are() {
        assert!(has_extension(r"C:\Users\me\Pictures\kova-app-1200x780.PNG", &["png"]));
        assert!(has_extension("/home/me/night.kovatheme", &["kovatheme", "json"]));
        for path in [r"C:\Users\me\Start Menu\Programs\Startup\x.bat", "theme.kovatheme.exe", "png", "/home/me/.bashrc", ""] {
            assert!(!has_extension(path, &["png", "kovatheme", "json"]), "{path}");
        }
    }

    #[test]
    fn only_config_like_files_on_local_paths_are_imported() {
        use super::import_path_problem as problem;
        for path in [r"C:\Users\me\sub.yaml", "/home/me/a.YML", "x.json", "x.txt", "x.conf", "/home/me/subscription", "/home/me/.config"] {
            assert!(problem(path, true).is_none() && problem(path, false).is_none(), "{path}");
        }
        for path in ["x.exe", "x.pem", "/etc/shadow.bak", "x.yaml.exe"] {
            assert!(problem(path, false).is_some(), "{path}");
        }
        for path in [r"\\server\share\a.yaml", r"\\.\PhysicalDrive0", r"\\?\C:\a.yaml", "//server/share/a.yaml"] {
            assert!(problem(path, true).is_some(), "{path}");
        }
        assert!(problem("//usr/x.yaml", false).is_none(), "a double slash is fine elsewhere");
    }

    #[test]
    fn a_pipe_or_a_folder_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        assert!(super::read_text_file(dir.path().to_string_lossy().into_owned()).is_err());
        let f = dir.path().join("a.txt");
        std::fs::write(&f, "hello").unwrap();
        assert_eq!(super::read_text_file(f.to_string_lossy().into_owned()).unwrap(), "hello");
    }

    #[test]
    fn pictures_are_told_by_their_first_bytes() {
        assert_eq!(picture_ext(b"\x89PNG\r\n\x1a\nrest"), Some("png"));
        assert_eq!(picture_ext(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("jpg"));
        assert_eq!(picture_ext(b"GIF89a..."), Some("gif"));
        assert_eq!(picture_ext(b"RIFF\0\0\0\0WEBPVP8 "), Some("webp"));
        assert_eq!(picture_ext(b"<svg xmlns="), None, "SVG can carry scripts: not taken");
        assert_eq!(picture_ext(b"MZ\x90\0"), None);
    }

    #[test]
    fn slot_names_stay_inside_the_folder() {
        assert!(valid_slot("app") && valid_slot("tab-proxies") && valid_slot("app-phone"));
        assert!(!valid_slot("") && !valid_slot("../x") && !valid_slot("a/b") && !valid_slot("App") && !valid_slot("a.b"));
    }

    #[test]
    fn paths_come_back_from_percent_encoding() {
        assert_eq!(percent_decode("C%3A%5CUsers%5C%D0%AF%5Ct.png"), r"C:\Users\Я\t.png");
        assert_eq!(percent_decode("100%"), "100%");
    }
}
