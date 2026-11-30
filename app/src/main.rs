//! Оболочка Tauri: окно, IPC между UI и ядром, сеть.

// В релизной сборке под Windows не открывать консольное окно.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod console;
mod known_hosts;
mod logging;
mod tls;
mod web_login;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use ibmc_core::login::{KvmMode, LoginError};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::{AppHandle, Manager, State};

use console::{Input, InputSender, UiEvent};
use known_hosts::KnownHosts;
use web_login::{Address, WebLoginError};

#[derive(Serialize)]
struct AppInfo {
    version: &'static str,
    core_version: &'static str,
    os: &'static str,
    arch: &'static str,
    log_directory: Option<String>,
}

/// Сведения о сборке для UI.
#[tauri::command]
fn app_info() -> AppInfo {
    AppInfo {
        version: env!("CARGO_PKG_VERSION"),
        core_version: ibmc_core::VERSION,
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        log_directory: logging::directory().map(|path| path.to_string_lossy().into_owned()),
    }
}

#[derive(Default)]
struct ConsoleState {
    input: Mutex<Option<InputSender>>,
    session_id: AtomicU64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Connected {
    fingerprint: String,
    /// Сертификат этого BMC встретился впервые и запомнен.
    new_certificate: bool,
    /// KVM-трафик не шифруется (`compress=0`): ввод с клавиатуры читаем в сети.
    unencrypted: bool,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum ConnectError {
    BadAddress,
    CertificateChanged { expected: String, actual: String },
    Failed { message: String },
}

impl From<WebLoginError> for ConnectError {
    fn from(e: WebLoginError) -> Self {
        match e {
            WebLoginError::CertificateChanged { expected, actual } => {
                ConnectError::CertificateChanged { expected, actual }
            }
            WebLoginError::Login(LoginError::Failed(_)) => ConnectError::Failed {
                message: "неверное имя пользователя или пароль".into(),
            },
            other => ConnectError::Failed {
                message: other.to_string(),
            },
        }
    }
}

/// Логин и запуск KVM-сессии. `trust` — отпечаток, которому пользователь явно доверился
/// после предупреждения о смене сертификата.
#[allow(clippy::too_many_arguments)]
#[tauri::command]
async fn connect(
    app: AppHandle,
    state: State<'_, ConsoleState>,
    address: String,
    user: String,
    password: String,
    exclusive: bool,
    trust: Option<String>,
    frames: Channel<InvokeResponseBody>,
    events: Channel<UiEvent>,
) -> Result<Connected, ConnectError> {
    disconnect(state.clone());
    let session_id = logging::new_session();
    state.session_id.store(session_id, Ordering::Relaxed);
    let address = Address::parse(&address).ok_or(ConnectError::BadAddress)?;
    let path = app
        .path()
        .app_data_dir()
        .map_err(|e| ConnectError::Failed {
            message: e.to_string(),
        })?
        .join("known_hosts.json");
    let mut known = KnownHosts::load(path);
    let remembered = known.get(&address.key());
    let mode = if exclusive {
        KvmMode::Exclusive
    } else {
        KvmMode::Shared
    };
    logging::event(
        session_id,
        "login_start",
        json!({ "host": address.host, "https_port": address.port, "exclusive": exclusive }),
    );
    let result = web_login::login(
        &address,
        &user,
        &password,
        mode,
        trust.or(remembered.clone()),
    )
    .await
    .map_err(|error| {
        let reason = match &error {
            WebLoginError::CertificateChanged { .. } => "certificate_changed",
            WebLoginError::Timeout => "timeout",
            WebLoginError::Network(_) => "network",
            WebLoginError::Tls(_) => "tls",
            WebLoginError::Http(_) => "http",
            WebLoginError::Login(_) => "login_response",
        };
        logging::event(session_id, "login_failed", json!({ "reason": reason }));
        ConnectError::from(error)
    })?;
    logging::event(
        session_id,
        "login_ok",
        json!({ "kvm_port": result.info.kvm_port, "encrypted": result.info.compress, "negotiate_kdf": !result.info.verify_value_ext.is_empty() }),
    );
    let new_certificate = remembered.as_deref() != Some(result.fingerprint.as_str());
    known
        .set(address.key(), result.fingerprint.clone())
        .map_err(|e| ConnectError::Failed {
            message: format!("не удалось сохранить отпечаток сертификата: {e}"),
        })?;
    let unencrypted = !result.info.compress;
    let sender = console::spawn(result.info, address.host, frames, events, session_id);
    *state.input.lock().unwrap() = Some(sender);
    Ok(Connected {
        fingerprint: result.fingerprint,
        new_certificate,
        unencrypted,
    })
}

#[tauri::command]
fn send_input(state: State<'_, ConsoleState>, input: Input) {
    if let Some(sender) = state.input.lock().unwrap().as_ref() {
        let _ = sender.send(input);
    }
}

#[tauri::command]
fn disconnect(state: State<'_, ConsoleState>) {
    if let Some(sender) = state.input.lock().unwrap().take() {
        let _ = sender.send(Input::Disconnect);
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
enum RendererStage {
    Received,
    Rendered,
    Error,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
enum PayloadKind {
    ArrayBuffer,
    Array,
    Other,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
enum RendererError {
    TypeError,
    RangeError,
    Other,
}

/// Только типы и размеры. Произвольные строки из WebView в журнал не принимаем.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct RendererReport {
    stage: RendererStage,
    payload_kind: PayloadKind,
    bytes: usize,
    width: Option<u16>,
    height: Option<u16>,
    blocks: Option<u16>,
    error: Option<RendererError>,
}

#[tauri::command]
fn report_video(state: State<'_, ConsoleState>, report: RendererReport) {
    logging::event(
        state.session_id.load(Ordering::Relaxed),
        "renderer",
        json!(report),
    );
}

#[tauri::command]
fn open_logs() -> Result<(), String> {
    let directory =
        logging::directory().ok_or("журнал недоступен: не удалось открыть каталог логов")?;
    #[cfg(target_os = "windows")]
    let result = std::process::Command::new("explorer.exe")
        .arg(&directory)
        .spawn();
    #[cfg(target_os = "macos")]
    let result = std::process::Command::new("open").arg(&directory).spawn();
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let result = std::process::Command::new("xdg-open")
        .arg(&directory)
        .spawn();
    let mut child = result.map_err(|error| error.to_string())?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

fn main() {
    tauri::Builder::default()
        .setup(|app| {
            let result = app.path().app_log_dir().map_err(|error| std::io::Error::other(error.to_string())).and_then(logging::init);
            if let Err(error) = result { eprintln!("журнал недоступен: {error}"); }
            logging::event(0, "app_start", json!({ "version": env!("CARGO_PKG_VERSION"), "os": std::env::consts::OS, "arch": std::env::consts::ARCH }));
            std::panic::set_hook(Box::new(|info| {
                // Текст panic может содержать данные протокола — сохраняем только место.
                let location = info.location().map(|location| format!("{}:{}", location.file(), location.line()));
                logging::event(0, "panic", json!({ "location": location }));
            }));
            Ok(())
        })
        .manage(ConsoleState::default())
        .invoke_handler(tauri::generate_handler![
            app_info, connect, send_input, disconnect, report_video, open_logs
        ])
        .run(tauri::generate_context!())
        .expect("ошибка запуска приложения");
}
