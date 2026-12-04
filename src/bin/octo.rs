use env_logger::Target;
use std::env;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::PathBuf;

use octo_dl::cli_flags::{CLI_BARE_FLAGS, CLI_VALUE_FLAGS, takes_value};
use octo_dl::config::ApiKey;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UiMode {
    Headless,
    Tui,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct RuntimeOptions {
    ui: Option<UiMode>,
    tui_listen: Option<String>,
    tui_attach: Option<String>,
    api_key: Option<ApiKey>,
    host: Option<String>,
    config_path: Option<PathBuf>,
}

/// The complete set of startup modes after command-line validation.
#[derive(Debug, Clone, PartialEq, Eq)]
enum StartupPlan {
    Cli,
    Tui {
        host: Option<String>,
        config_path: Option<PathBuf>,
        listen: Option<SocketAddr>,
    },
    Headless {
        host: Option<String>,
        config_path: Option<PathBuf>,
        listen: Option<SocketAddr>,
    },
    Attach {
        addr: SocketAddr,
        config_path: Option<PathBuf>,
        api_key: Option<ApiKey>,
    },
}

/// Returns true if `args` contains positional arguments (URLs, DLC paths, etc.)
/// as opposed to just flags and their values.
fn has_positional_args(args: &[String]) -> bool {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if takes_value(arg) {
            i += 2; // skip flag + its value
        } else if arg.starts_with('-') {
            i += 1; // skip bare flag
        } else {
            return true; // positional arg found
        }
    }
    false
}

fn print_usage() {
    eprintln!("Usage: octo [MODE] [OPTIONS] [url|dlc]...");
    eprintln!();
    eprintln!("Modes:");
    eprintln!("  --tui               Launch interactive terminal TUI");
    eprintln!("  --headless          Start headless API service");
    eprintln!("  --tui --tui-attach ADDR");
    eprintln!("                      Attach an interactive terminal UI to ADDR");
    eprintln!("  --ui tui|headless   Equivalent explicit form for mode selection");
    eprintln!("  (default)           CLI download mode when URLs/DLC files are provided");
    eprintln!();
    eprintln!("Global options:");
    eprintln!("  --tui-listen ADDR   Publish remote TUI attach stream on loopback ADDR");
    eprintln!("  --host <HOST>       Bind address for API server when enabled");
    eprintln!("  --config <PATH>     Config file override for TUI/headless mode");
    eprintln!("                      (default: ./config.toml when present)");
    eprintln!("                      Also supplies the API key for --tui-attach");
    eprintln!("  OCTO_API_KEY[_FILE]  API key override for --tui-attach");
    eprintln!("  --api-key <KEY>     API key for an authenticated TUI attach");
    eprintln!("  -h, --help          Show this help");
    eprintln!();
    eprintln!("Run 'octo --tui --help' or 'octo --help' for mode-specific options.");
}

fn print_tui_usage() {
    eprintln!("Usage: octo --tui [OPTIONS]");
    eprintln!();
    eprintln!("Options:");
    eprintln!("  --tui               Launch interactive terminal TUI");
    eprintln!("  --host <HOST>       Bind address for the API server when enabled");
    eprintln!("  --tui-listen ADDR   Publish remote TUI attach stream on loopback ADDR");
    eprintln!("  --config <PATH>     Config file override");
    eprintln!("                      Also supplies the API key for --tui-attach");
    eprintln!("  OCTO_API_KEY[_FILE]  API key override for --tui-attach");
    eprintln!("  --api-key <KEY>     API key for an authenticated TUI attach");
    eprintln!("  -h, --help          Show this help");
}

fn print_headless_usage() {
    eprintln!("Usage: octo --headless [OPTIONS]");
    eprintln!();
    eprintln!("Options:");
    eprintln!("  --headless          Start headless API service");
    eprintln!("  --host <HOST>       Bind address for the API server");
    eprintln!("  --tui-listen ADDR   Publish remote TUI attach stream on loopback ADDR");
    eprintln!("  --config <PATH>     Config file override");
    eprintln!("  -h, --help          Show this help");
}

fn help_requested(args: &[String]) -> bool {
    args.iter().any(|arg| arg == "-h" || arg == "--help")
}

const fn startup_log_mode(options: &RuntimeOptions) -> Option<&'static str> {
    match options.ui {
        Some(UiMode::Tui) => None,
        Some(UiMode::Headless) => Some("headless"),
        None => Some("cli"),
    }
}

fn init_logger(options: &RuntimeOptions) {
    let mut builder =
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("octo_dl=info"));
    if let Some(writer) = log_writer(options) {
        builder.target(Target::Pipe(writer));
    }
    builder.init();
}

fn log_writer(options: &RuntimeOptions) -> Option<Box<dyn Write + Send>> {
    let primary_writer = match options.ui {
        Some(UiMode::Headless) => Some(headless_log_writer()),
        Some(UiMode::Tui) if native_tui_log_detachment_required(options) => {
            Some(native_tui_log_writer())
        }
        _ => None,
    };
    let debug_file_writer = (debug_logging_enabled()
        && native_tui_log_detachment_required(options))
    .then(debug_log_file_writer)
    .flatten();

    match (primary_writer, debug_file_writer) {
        (None, None) => None,
        (Some(writer), None) | (None, Some(writer)) => Some(writer),
        (Some(primary), Some(debug_file)) => Some(Box::new(TeeWriter::new(primary, debug_file))),
    }
}

fn debug_logging_enabled() -> bool {
    env::var("RUST_LOG").is_ok_and(|value| {
        let value = value.to_ascii_lowercase();
        value.contains("debug") || value.contains("trace")
    })
}

fn debug_log_file_writer() -> Option<Box<dyn Write + Send>> {
    RotatingLogWriter::open(PathBuf::from("debug.log"), MAX_NATIVE_TUI_LOG_BYTES)
        .ok()
        .map(|writer| Box::new(writer) as Box<dyn Write + Send>)
}

fn headless_log_writer() -> Box<dyn Write + Send> {
    Box::new(io::LineWriter::new(io::stdout()))
}

struct TeeWriter {
    primary: Box<dyn Write + Send>,
    secondary: Box<dyn Write + Send>,
}

impl TeeWriter {
    fn new(primary: Box<dyn Write + Send>, secondary: Box<dyn Write + Send>) -> Self {
        Self { primary, secondary }
    }
}

impl Write for TeeWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.primary.write_all(buf)?;
        self.secondary.write_all(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.primary.flush()?;
        self.secondary.flush()
    }
}

fn native_tui_log_detachment_required(options: &RuntimeOptions) -> bool {
    options.ui == Some(UiMode::Tui) && options.tui_attach.is_none()
}

fn set_ui_mode(options: &mut RuntimeOptions, mode: UiMode, flag: &str) -> Result<(), String> {
    match options.ui {
        Some(existing) if existing != mode => Err(format!(
            "{flag} conflicts with previously selected mode {}; choose one of --tui, --headless, or --ui",
            match existing {
                UiMode::Headless => "headless",
                UiMode::Tui => "tui",
            }
        )),
        _ => {
            options.ui = Some(mode);
            Ok(())
        }
    }
}

fn parse_runtime_options(args: &[String]) -> Result<RuntimeOptions, String> {
    let mut options = RuntimeOptions::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--tui" => set_ui_mode(&mut options, UiMode::Tui, "--tui")?,
            "--headless" => set_ui_mode(&mut options, UiMode::Headless, "--headless")?,
            "--api" | "--web" => {
                return Err(format!(
                    "{} has been removed; use --headless/--tui or --ui headless|tui, plus --tui-listen/--tui-attach",
                    args[i]
                ));
            }
            "--ui" => {
                i += 1;
                let Some(value) = args.get(i) else {
                    return Err("--ui requires headless or tui".to_string());
                };
                let mode = match value.as_str() {
                    "headless" => UiMode::Headless,
                    "tui" => UiMode::Tui,
                    _ => return Err(format!("invalid --ui value {value:?}; use headless or tui")),
                };
                set_ui_mode(&mut options, mode, "--ui")?;
            }
            "--tui-listen" => {
                i += 1;
                let Some(value) = args.get(i) else {
                    return Err("--tui-listen requires IP:PORT".to_string());
                };
                options.tui_listen = Some(value.clone());
            }
            "--tui-attach" => {
                i += 1;
                let Some(value) = args.get(i) else {
                    return Err("--tui-attach requires IP:PORT".to_string());
                };
                options.tui_attach = Some(value.clone());
            }
            "--api-key" => {
                i += 1;
                let Some(value) = args.get(i) else {
                    return Err("--api-key requires a value".to_string());
                };
                options.api_key =
                    Some(ApiKey::new(value.clone()).map_err(|error| error.to_string())?);
            }
            "--host" => {
                i += 1;
                let Some(value) = args.get(i) else {
                    return Err("--host requires a value".to_string());
                };
                options.host = Some(value.clone());
            }
            "--config" => {
                i += 1;
                let Some(value) = args.get(i) else {
                    return Err("--config requires a path".to_string());
                };
                options.config_path = Some(PathBuf::from(value));
            }
            flag if CLI_VALUE_FLAGS.contains(&flag) => {
                i += 1;
                if args.get(i).is_none() {
                    return Err(format!("{flag} requires a value"));
                }
            }
            flag if CLI_BARE_FLAGS.contains(&flag) || flag == "-h" || flag == "--help" => {}
            arg if arg.starts_with('-') => return Err(format!("unknown option {arg}")),
            _ => {}
        }
        i += 1;
    }

    if options.tui_attach.is_some() {
        if options.tui_listen.is_some() {
            return Err("--tui-attach cannot be combined with --tui-listen".to_string());
        }
        if options.ui == Some(UiMode::Headless) {
            return Err("--tui-attach requires TUI mode (--tui or --ui tui)".to_string());
        }
        if options.ui.is_none() {
            options.ui = Some(UiMode::Tui);
        }
        return Ok(options);
    }

    if options.ui.is_none() && options.tui_listen.is_some() {
        options.ui = Some(UiMode::Headless);
    }

    Ok(options)
}

fn startup_plan(options: RuntimeOptions) -> Result<StartupPlan, String> {
    let host = options.host;
    let listen = options
        .tui_listen
        .as_deref()
        .map(octo_dl::config::parse_loopback_addr)
        .transpose()?;

    if let Some(value) = options.tui_attach {
        return Ok(StartupPlan::Attach {
            addr: octo_dl::config::parse_loopback_addr(&value)?,
            config_path: options.config_path,
            api_key: options.api_key,
        });
    }

    Ok(match options.ui {
        Some(UiMode::Tui) => StartupPlan::Tui {
            host,
            config_path: options.config_path,
            listen,
        },
        Some(UiMode::Headless) => StartupPlan::Headless {
            host,
            config_path: options.config_path,
            listen,
        },
        None => StartupPlan::Cli,
    })
}

const MAX_NATIVE_TUI_LOG_BYTES: u64 = 5 * 1024 * 1024;

struct RotatingLogWriter {
    path: PathBuf,
    file: File,
    written: u64,
    max_bytes: u64,
}

impl RotatingLogWriter {
    fn open(path: PathBuf, max_bytes: u64) -> io::Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let max_bytes = max_bytes.max(1);
        let file = open_private_append_file(&path)?;
        let written = file.metadata().map_or(0, |metadata| metadata.len());
        let mut writer = Self {
            path,
            file,
            written,
            max_bytes,
        };
        if writer.written >= writer.max_bytes {
            writer.rotate()?;
        }
        Ok(writer)
    }

    fn rotated_path(&self) -> PathBuf {
        let mut rotated = self.path.as_os_str().to_os_string();
        rotated.push(".1");
        PathBuf::from(rotated)
    }

    fn rotate(&mut self) -> io::Result<()> {
        let _ = self.file.flush();
        let rotated = self.rotated_path();
        if self.path.exists() {
            std::fs::rename(&self.path, &rotated)?;
            set_owner_only_file_permissions(&rotated)?;
        }
        self.file = open_private_truncated_file(&self.path)?;
        self.written = 0;
        Ok(())
    }
}

impl Write for RotatingLogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let incoming = u64::try_from(buf.len()).unwrap_or(u64::MAX);
        if self.written > 0 && self.written.saturating_add(incoming) > self.max_bytes {
            self.rotate()?;
        }
        let count = self.file.write(buf)?;
        self.written = self
            .written
            .saturating_add(u64::try_from(count).unwrap_or(u64::MAX));
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn open_private_append_file(path: &std::path::Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    set_owner_only_file_permissions(path)?;
    Ok(file)
}

fn open_private_truncated_file(path: &std::path::Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    set_owner_only_file_permissions(path)?;
    Ok(file)
}

fn set_owner_only_file_permissions(path: &std::path::Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

fn native_tui_log_writer() -> Box<dyn Write + Send> {
    match RotatingLogWriter::open(native_tui_log_path(), MAX_NATIVE_TUI_LOG_BYTES) {
        Ok(writer) => Box::new(writer),
        Err(_) => Box::new(io::sink()),
    }
}

fn native_tui_log_path() -> PathBuf {
    octo_dl::SessionSnapshot::app_state_dir().join("native-tui.log")
}

fn handle_help(args: &[String], ui: Option<UiMode>) {
    if !help_requested(args) {
        return;
    }

    match ui {
        Some(UiMode::Tui) => {
            print_tui_usage();
            std::process::exit(0);
        }
        Some(UiMode::Headless) => {
            print_headless_usage();
            std::process::exit(0);
        }
        None => {
            if args.iter().all(|arg| arg == "-h" || arg == "--help") {
                print_usage();
                std::process::exit(0);
            }
        }
    }
}

#[cfg(all(feature = "tui", test))]
fn load_attach_config(options: &RuntimeOptions) -> io::Result<octo_dl::tui::AttachConfig> {
    load_attach_config_values(options.config_path.as_deref(), options.api_key.clone())
}

#[cfg(feature = "tui")]
fn load_attach_config_values(
    config_path: Option<&std::path::Path>,
    api_key: Option<ApiKey>,
) -> io::Result<octo_dl::tui::AttachConfig> {
    if let Some(api_key) = api_key {
        return Ok(octo_dl::tui::AttachConfig::from_api_key(Some(api_key)));
    }

    let api_key = octo_dl::tui::attach_api_key(config_path)?;
    Ok(octo_dl::tui::AttachConfig::from_api_key(api_key))
}

#[tokio::main]
async fn main() -> octo_dl::Result<()> {
    // Scan for global flags without consuming — sub-modules re-parse for their own flags
    let args: Vec<String> = env::args().skip(1).collect();
    let options = parse_runtime_options(&args).unwrap_or_else(|error| {
        eprintln!("Error: {error}");
        std::process::exit(1);
    });
    init_logger(&options);

    handle_help(&args, options.ui);

    let plan = startup_plan(options.clone()).unwrap_or_else(|error| {
        eprintln!("Error: {error}");
        std::process::exit(1);
    });

    if let Some(mode) = startup_log_mode(&options) {
        log::info!("Starting octo in {mode} mode");
    }

    match plan {
        StartupPlan::Attach {
            addr,
            config_path,
            api_key,
        } => {
            #[cfg(feature = "tui")]
            {
                let attach_config = load_attach_config_values(config_path.as_deref(), api_key)
                    .unwrap_or_else(|error| {
                        eprintln!("Error loading attach configuration: {error}");
                        std::process::exit(1);
                    });
                return octo_dl::tui::run_attach(addr, attach_config)
                    .await
                    .map_err(octo_dl::Error::Io);
            }
            #[cfg(not(feature = "tui"))]
            {
                let _ = (addr, config_path, api_key);
                eprintln!("TUI support not compiled in");
                std::process::exit(1);
            }
        }
        StartupPlan::Tui {
            host,
            config_path,
            listen,
        } => {
            #[cfg(feature = "tui")]
            {
                let host_mode = octo_dl::tui::ApiHostMode::interactive(host);
                octo_dl::tui::run(host_mode, config_path.as_deref(), listen)
                    .await
                    .map_err(octo_dl::Error::Io)
            }
            #[cfg(not(feature = "tui"))]
            {
                let _ = (host, config_path, listen);
                eprintln!("TUI support not compiled in");
                std::process::exit(1);
            }
        }
        StartupPlan::Headless {
            host,
            config_path,
            listen,
        } => {
            #[cfg(feature = "tui")]
            {
                let host_mode = octo_dl::tui::ApiHostMode::headless(host);
                octo_dl::tui::run_api_only(host_mode, config_path.as_deref(), listen)
                    .await
                    .map_err(octo_dl::Error::Io)
            }
            #[cfg(not(feature = "tui"))]
            {
                let _ = (host, config_path, listen);
                eprintln!("API support requires the 'tui' feature");
                std::process::exit(1);
            }
        }
        StartupPlan::Cli => {
            // CLI mode — check if there are any positional args (URLs/DLC)
            let has_positional = has_positional_args(&args);
            if !has_positional && !args.iter().any(|a| a == "-r" || a == "--resume") {
                // No URLs, no --resume, and not TUI/API — show help
                if args.is_empty() {
                    print_usage();
                    std::process::exit(0);
                }
            }

            #[cfg(feature = "cli")]
            {
                octo_dl::cli::run().await
            }
            #[cfg(not(feature = "cli"))]
            {
                eprintln!("CLI support not compiled in");
                std::process::exit(1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positional_args_ignore_cli_flag_values() {
        let args = vec![
            "--ui".to_string(),
            "headless".to_string(),
            "--chunks".to_string(),
            "4".to_string(),
        ];
        assert!(!has_positional_args(&args));
    }

    #[test]
    fn positional_args_detect_url_after_global_flag_value() {
        let args = vec![
            "--host".to_string(),
            "0.0.0.0".to_string(),
            "https://mega.nz/file/test".to_string(),
        ];
        assert!(has_positional_args(&args));
    }

    #[test]
    fn help_requested_matches_global_help_flags() {
        assert!(help_requested(&["--tui".to_string(), "--help".to_string()]));
        assert!(help_requested(&["-h".to_string()]));
        assert!(!help_requested(&["--tui".to_string()]));
    }

    #[test]
    fn native_tui_log_detachment_only_applies_to_local_tui() {
        assert!(native_tui_log_detachment_required(&RuntimeOptions {
            ui: Some(UiMode::Tui),
            ..RuntimeOptions::default()
        }));
        assert!(!native_tui_log_detachment_required(&RuntimeOptions {
            ui: Some(UiMode::Headless),
            ..RuntimeOptions::default()
        }));
        assert!(!native_tui_log_detachment_required(&RuntimeOptions {
            ui: Some(UiMode::Tui),
            tui_attach: Some("127.0.0.1:9724".to_string()),
            ..RuntimeOptions::default()
        }));
    }

    #[test]
    fn startup_log_mode_skips_tui_and_labels_non_tui_modes() {
        assert_eq!(startup_log_mode(&RuntimeOptions::default()), Some("cli"));
        assert_eq!(
            startup_log_mode(&RuntimeOptions {
                ui: Some(UiMode::Headless),
                ..RuntimeOptions::default()
            }),
            Some("headless")
        );
        assert_eq!(
            startup_log_mode(&RuntimeOptions {
                ui: Some(UiMode::Tui),
                ..RuntimeOptions::default()
            }),
            None
        );
    }

    #[test]
    fn runtime_options_reject_old_mode_flags() {
        assert!(parse_runtime_options(&["--api".to_string()]).is_err());
        assert!(parse_runtime_options(&["--web".to_string()]).is_err());
    }

    #[test]
    fn runtime_options_reject_unknown_flags() {
        let error = parse_runtime_options(&["--definitely-not-a-flag".to_string()])
            .expect_err("unknown runtime flags should be rejected");
        assert!(error.contains("unknown option"));
    }

    #[test]
    fn runtime_options_allow_cli_owned_flags() {
        let options = parse_runtime_options(&[
            "--parallel".to_string(),
            "3".to_string(),
            "--chunks".to_string(),
            "2".to_string(),
        ])
        .expect("CLI-owned flags should reach the CLI parser");
        assert_eq!(options, RuntimeOptions::default());
    }

    #[test]
    fn runtime_options_parse_new_ui_modes() {
        let options =
            parse_runtime_options(&["--tui".to_string()]).expect("--tui should select TUI mode");
        assert_eq!(options.ui, Some(UiMode::Tui));

        let options = parse_runtime_options(&["--headless".to_string()])
            .expect("--headless should select headless mode");
        assert_eq!(options.ui, Some(UiMode::Headless));

        let options = parse_runtime_options(&[
            "--ui".to_string(),
            "tui".to_string(),
            "--tui-listen".to_string(),
            "127.0.0.1:9724".to_string(),
        ])
        .expect("new mode flags should parse");
        assert_eq!(options.ui, Some(UiMode::Tui));
        assert_eq!(options.tui_listen.as_deref(), Some("127.0.0.1:9724"));

        let options =
            parse_runtime_options(&["--tui-attach".to_string(), "127.0.0.1:9724".to_string()])
                .expect("attach should parse");
        assert_eq!(options.ui, Some(UiMode::Tui));
        assert_eq!(options.tui_attach.as_deref(), Some("127.0.0.1:9724"));

        let options = parse_runtime_options(&[
            "--headless".to_string(),
            "--host".to_string(),
            "0.0.0.0".to_string(),
        ])
        .expect("headless host override should parse");
        assert_eq!(options.ui, Some(UiMode::Headless));
        assert_eq!(options.host.as_deref(), Some("0.0.0.0"));
    }

    #[test]
    fn runtime_options_parse_attach_api_key() {
        let args = vec![
            "--tui-attach".to_string(),
            "127.0.0.1:9724".to_string(),
            "--api-key".to_string(),
            "attach-secret".to_string(),
        ];

        let options = parse_runtime_options(&args).expect("attach API key should parse");

        assert_eq!(
            options.api_key.as_ref().map(ApiKey::expose_secret),
            Some("attach-secret")
        );
        assert!(!has_positional_args(&args));
    }

    #[test]
    fn runtime_options_reject_missing_attach_api_key() {
        let error = parse_runtime_options(&[
            "--tui-attach".to_string(),
            "127.0.0.1:9724".to_string(),
            "--api-key".to_string(),
        ])
        .expect_err("an API key value is required");

        assert!(error.contains("--api-key requires a value"));
    }

    #[test]
    #[cfg(feature = "tui")]
    fn attach_config_loads_api_key_from_explicit_config() {
        let directory = tempfile::tempdir().expect("temporary directory should exist");
        let config_path = directory.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[credentials]\nemail = \"\"\npassword = \"\"\n[api]\napi_key = \"config-secret\"\n",
        )
        .expect("config should be writable");

        let options = RuntimeOptions {
            config_path: Some(config_path),
            ..RuntimeOptions::default()
        };

        let config = load_attach_config(&options).expect("attach config should load");

        assert_eq!(
            config.api_key.as_ref().map(ApiKey::expose_secret),
            Some("config-secret")
        );
    }

    #[test]
    #[cfg(feature = "tui")]
    fn explicit_attach_api_key_takes_precedence_over_config() {
        let directory = tempfile::tempdir().expect("temporary directory should exist");
        let config_path = directory.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[credentials]\nemail = \"\"\npassword = \"\"\n[api]\napi_key = \"config-secret\"\n",
        )
        .expect("config should be writable");

        let options = RuntimeOptions {
            api_key: Some(ApiKey::new("explicit-secret").expect("test API key")),
            config_path: Some(config_path),
            ..RuntimeOptions::default()
        };

        let config = load_attach_config(&options).expect("explicit key should be accepted");

        assert_eq!(
            config.api_key.as_ref().map(ApiKey::expose_secret),
            Some("explicit-secret")
        );
    }

    #[test]
    fn runtime_options_reject_conflicting_mode_flags() {
        let error = parse_runtime_options(&["--tui".to_string(), "--headless".to_string()])
            .expect_err("conflicting aliases should reject");
        assert!(error.contains("conflicts"));

        let error = parse_runtime_options(&[
            "--headless".to_string(),
            "--ui".to_string(),
            "tui".to_string(),
        ])
        .expect_err("mixed explicit/conflicting modes should reject");
        assert!(error.contains("conflicts"));
    }

    #[test]
    fn runtime_options_reject_attach_combinations() {
        let error = parse_runtime_options(&[
            "--tui-attach".to_string(),
            "127.0.0.1:9724".to_string(),
            "--ui".to_string(),
            "headless".to_string(),
        ])
        .expect_err("attach cannot run in headless mode");
        assert!(error.contains("requires TUI mode"));

        let error = parse_runtime_options(&[
            "--tui-attach".to_string(),
            "127.0.0.1:9724".to_string(),
            "--tui-listen".to_string(),
            "127.0.0.1:9725".to_string(),
        ])
        .expect_err("attach cannot listen");
        assert!(error.contains("cannot be combined"));
    }

    #[test]
    fn startup_plan_owns_validated_mode_inputs() {
        let options = parse_runtime_options(&[
            "--tui".to_string(),
            "--host".to_string(),
            "127.0.0.1".to_string(),
            "--tui-listen".to_string(),
            "[::1]:9724".to_string(),
        ])
        .expect("TUI options should parse");

        assert_eq!(
            startup_plan(options).expect("startup plan should validate"),
            StartupPlan::Tui {
                host: Some("127.0.0.1".to_string()),
                config_path: None,
                listen: Some("[::1]:9724".parse().unwrap()),
            }
        );
    }

    #[test]
    fn startup_plan_rejects_non_loopback_attach_and_listen_addresses() {
        let options = parse_runtime_options(&[
            "--headless".to_string(),
            "--tui-listen".to_string(),
            "192.168.1.5:9724".to_string(),
        ])
        .expect("mode parsing should defer address validation");
        assert!(startup_plan(options).is_err());

        let options =
            parse_runtime_options(&["--tui-attach".to_string(), "192.168.1.5:9724".to_string()])
                .expect("attach parsing should defer address validation");
        assert!(startup_plan(options).is_err());
    }

    #[test]
    fn rotating_log_writer_enforces_owner_only_permissions_and_caps_size() {
        let dir = tempfile::tempdir().expect("temp dir should exist");
        let log_path = dir.path().join("native-tui.log");
        let mut writer =
            RotatingLogWriter::open(log_path.clone(), 16).expect("rotating log writer should open");

        writer.write_all(b"0123456789").unwrap();
        writer.write_all(b"abcdefghij").unwrap();
        writer.flush().unwrap();

        let rotated_path = writer.rotated_path();
        assert_eq!(std::fs::read(&rotated_path).unwrap(), b"0123456789");
        assert_eq!(std::fs::read(&log_path).unwrap(), b"abcdefghij");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&log_path).unwrap().permissions().mode() & 0o777;
            let rotated_mode = std::fs::metadata(&rotated_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
            assert_eq!(rotated_mode, 0o600);
        }
    }
}
