use env_logger::Target;
use std::env;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::PathBuf;

use octo_dl::config::ApiKey;

const CLI_VALUE_FLAGS: &[&str] = &["-j", "--chunks", "-p", "--parallel"];
const CLI_BARE_FLAGS: &[&str] = &["-f", "--force", "-r", "--resume"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HelpTopic {
    General,
    Tui,
    Headless,
}

/// The complete set of startup modes after command-line validation.
#[derive(Debug, Clone, PartialEq, Eq)]
enum StartupPlan {
    Help(HelpTopic),
    Cli {
        args: Vec<String>,
        config_path: Option<PathBuf>,
    },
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

impl StartupPlan {
    const fn startup_log_mode(&self) -> Option<&'static str> {
        match self {
            Self::Cli { .. } => Some("cli"),
            Self::Headless { .. } => Some("headless"),
            Self::Tui { .. } | Self::Attach { .. } | Self::Help(_) => None,
        }
    }

    const fn detaches_native_tui_logs(&self) -> bool {
        match self {
            Self::Tui { .. } => true,
            Self::Cli { .. } | Self::Headless { .. } | Self::Attach { .. } | Self::Help(_) => false,
        }
    }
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

fn init_logger(plan: &StartupPlan) {
    let mut builder =
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("octo_dl=info"));
    if let Some(writer) = log_writer(plan) {
        builder.target(Target::Pipe(writer));
    }
    builder.init();
}

fn log_writer(plan: &StartupPlan) -> Option<Box<dyn Write + Send>> {
    let primary_writer = match plan {
        StartupPlan::Headless { .. } => Some(headless_log_writer()),
        StartupPlan::Tui { .. } => Some(native_tui_log_writer()),
        StartupPlan::Cli { .. } | StartupPlan::Attach { .. } | StartupPlan::Help(_) => None,
    };
    let debug_file_writer = (debug_logging_enabled() && plan.detaches_native_tui_logs())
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum SelectedMode {
    Headless,
    Tui,
}

impl SelectedMode {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Headless => "headless",
            Self::Tui => "tui",
        }
    }
}

fn set_mode(
    selected: &mut Option<SelectedMode>,
    mode: SelectedMode,
    flag: &str,
) -> Result<(), String> {
    match *selected {
        Some(existing) if existing != mode => Err(format!(
            "{flag} conflicts with previously selected mode {}; choose one of --tui, --headless, or --ui",
            existing.as_str()
        )),
        _ => {
            *selected = Some(mode);
            Ok(())
        }
    }
}

fn next_flag_value<'a>(
    iter: &mut std::slice::Iter<'a, String>,
    message: &str,
) -> Result<&'a String, String> {
    iter.next().ok_or_else(|| message.to_string())
}

fn parse_startup_plan(args: &[String]) -> Result<StartupPlan, String> {
    let mut mode: Option<SelectedMode> = None;
    let mut tui_listen: Option<String> = None;
    let mut tui_attach: Option<String> = None;
    let mut api_key: Option<ApiKey> = None;
    let mut host: Option<String> = None;
    let mut config_path: Option<PathBuf> = None;
    let mut saw_help = false;
    let mut only_help = true;
    let mut cli_args = Vec::new();

    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                saw_help = true;
                cli_args.push(arg.clone());
                continue;
            }
            "--tui" => set_mode(&mut mode, SelectedMode::Tui, "--tui")?,
            "--headless" => set_mode(&mut mode, SelectedMode::Headless, "--headless")?,
            "--api" | "--web" => {
                return Err(format!(
                    "{arg} has been removed; use --headless/--tui or --ui headless|tui, plus --tui-listen/--tui-attach"
                ));
            }
            "--ui" => {
                let value = next_flag_value(&mut iter, "--ui requires headless or tui")?;
                let parsed = match value.as_str() {
                    "headless" => SelectedMode::Headless,
                    "tui" => SelectedMode::Tui,
                    _ => return Err(format!("invalid --ui value {value:?}; use headless or tui")),
                };
                set_mode(&mut mode, parsed, "--ui")?;
            }
            "--tui-listen" => {
                tui_listen =
                    Some(next_flag_value(&mut iter, "--tui-listen requires IP:PORT")?.clone());
            }
            "--tui-attach" => {
                tui_attach =
                    Some(next_flag_value(&mut iter, "--tui-attach requires IP:PORT")?.clone());
            }
            "--api-key" => {
                let value = next_flag_value(&mut iter, "--api-key requires a value")?;
                api_key = Some(ApiKey::new(value.as_str()).map_err(|error| error.to_string())?);
            }
            "--host" => {
                host = Some(next_flag_value(&mut iter, "--host requires a value")?.clone());
            }
            "--config" => {
                config_path = Some(PathBuf::from(next_flag_value(
                    &mut iter,
                    "--config requires a path",
                )?));
            }
            flag if CLI_VALUE_FLAGS.contains(&flag) => {
                let value = next_flag_value(&mut iter, &format!("{flag} requires a value"))?;
                cli_args.push(arg.clone());
                cli_args.push(value.clone());
            }
            flag if CLI_BARE_FLAGS.contains(&flag) => {
                cli_args.push(arg.clone());
            }
            arg if arg.starts_with('-') => return Err(format!("unknown option {arg}")),
            _ => {
                cli_args.push(arg.clone());
            }
        }
        only_help = false;
    }

    finalize_startup_plan(
        mode,
        tui_listen.as_deref(),
        tui_attach.as_deref(),
        api_key,
        host,
        config_path,
        cli_args,
        saw_help,
        only_help,
        args.is_empty(),
    )
}

#[allow(clippy::too_many_arguments)]
fn finalize_startup_plan(
    mut mode: Option<SelectedMode>,
    tui_listen: Option<&str>,
    tui_attach: Option<&str>,
    api_key: Option<ApiKey>,
    host: Option<String>,
    config_path: Option<PathBuf>,
    cli_args: Vec<String>,
    saw_help: bool,
    only_help: bool,
    args_empty: bool,
) -> Result<StartupPlan, String> {
    if tui_attach.is_some() {
        if tui_listen.is_some() {
            return Err("--tui-attach cannot be combined with --tui-listen".to_string());
        }
        if mode == Some(SelectedMode::Headless) {
            return Err("--tui-attach requires TUI mode (--tui or --ui tui)".to_string());
        }
        if mode.is_none() {
            mode = Some(SelectedMode::Tui);
        }
    } else if mode.is_none() && tui_listen.is_some() {
        mode = Some(SelectedMode::Headless);
    }

    if saw_help {
        match mode {
            Some(SelectedMode::Tui) => return Ok(StartupPlan::Help(HelpTopic::Tui)),
            Some(SelectedMode::Headless) => return Ok(StartupPlan::Help(HelpTopic::Headless)),
            None if only_help => return Ok(StartupPlan::Help(HelpTopic::General)),
            None => {}
        }
    }
    if args_empty {
        return Ok(StartupPlan::Help(HelpTopic::General));
    }

    let listen = tui_listen
        .map(octo_dl::config::parse_loopback_addr)
        .transpose()?;

    if let Some(value) = tui_attach {
        return Ok(StartupPlan::Attach {
            addr: octo_dl::config::parse_loopback_addr(value)?,
            config_path,
            api_key,
        });
    }

    Ok(match mode {
        Some(SelectedMode::Tui) => StartupPlan::Tui {
            host,
            config_path,
            listen,
        },
        Some(SelectedMode::Headless) => StartupPlan::Headless {
            host,
            config_path,
            listen,
        },
        None => StartupPlan::Cli {
            args: cli_args,
            config_path,
        },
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
        let file = open_private_file(&path, false)?;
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
        self.path.with_added_extension("1")
    }

    fn rotate(&mut self) -> io::Result<()> {
        let _ = self.file.flush();
        let rotated = self.rotated_path();
        if self.path.exists() {
            std::fs::rename(&self.path, &rotated)?;
            set_owner_only_permissions(&rotated)?;
        }
        self.file = open_private_file(&self.path, true)?;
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

fn open_private_file(path: &std::path::Path, truncate: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true);
    if truncate {
        options.write(true).truncate(true);
    } else {
        options.append(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

fn set_owner_only_permissions(path: &std::path::Path) -> io::Result<()> {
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

#[cfg(feature = "tui")]
fn load_attach_config(
    config_path: Option<&std::path::Path>,
    api_key: Option<ApiKey>,
) -> io::Result<octo_dl::tui::AttachConfig> {
    let api_key = match api_key {
        Some(api_key) => Some(api_key),
        None => octo_dl::tui::attach_api_key(config_path)?,
    };
    Ok(octo_dl::tui::AttachConfig::from_api_key(api_key))
}

#[tokio::main]
async fn main() -> octo_dl::Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    let plan = parse_startup_plan(&args).unwrap_or_else(|error| {
        eprintln!("Error: {error}");
        std::process::exit(1);
    });
    if let StartupPlan::Help(topic) = plan {
        match topic {
            HelpTopic::General => print_usage(),
            HelpTopic::Tui => print_tui_usage(),
            HelpTopic::Headless => print_headless_usage(),
        }
        return Ok(());
    }

    init_logger(&plan);
    if let Some(mode) = plan.startup_log_mode() {
        log::info!("Starting octo in {mode} mode");
    }

    match plan {
        StartupPlan::Help(_) => unreachable!("help exits before dispatch"),
        StartupPlan::Attach {
            addr,
            config_path,
            api_key,
        } => {
            #[cfg(feature = "tui")]
            {
                let attach_config = load_attach_config(config_path.as_deref(), api_key)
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
        StartupPlan::Cli { args, config_path } => {
            #[cfg(feature = "cli")]
            {
                octo_dl::cli::run(args, config_path).await
            }
            #[cfg(not(feature = "cli"))]
            {
                let _ = (args, config_path);
                eprintln!("CLI support not compiled in");
                std::process::exit(1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    #[test]
    fn help_flags_select_matching_help_topic() {
        assert_eq!(
            parse_startup_plan(&args(&["--tui", "--help"])).unwrap(),
            StartupPlan::Help(HelpTopic::Tui)
        );
        assert_eq!(
            parse_startup_plan(&args(&["--headless", "-h"])).unwrap(),
            StartupPlan::Help(HelpTopic::Headless)
        );
        assert_eq!(
            parse_startup_plan(&args(&["-h"])).unwrap(),
            StartupPlan::Help(HelpTopic::General)
        );
        assert_eq!(
            parse_startup_plan(&[]).unwrap(),
            StartupPlan::Help(HelpTopic::General)
        );
        assert_eq!(
            parse_startup_plan(&args(&["--chunks", "4", "--help"])).unwrap(),
            StartupPlan::Cli {
                args: args(&["--chunks", "4", "--help"]),
                config_path: None,
            }
        );
    }

    #[test]
    fn native_tui_log_detachment_only_applies_to_local_tui() {
        assert!(
            StartupPlan::Tui {
                host: None,
                config_path: None,
                listen: None,
            }
            .detaches_native_tui_logs()
        );
        assert!(
            !StartupPlan::Headless {
                host: None,
                config_path: None,
                listen: None,
            }
            .detaches_native_tui_logs()
        );
        assert!(
            !StartupPlan::Attach {
                addr: "127.0.0.1:9724".parse().unwrap(),
                config_path: None,
                api_key: None,
            }
            .detaches_native_tui_logs()
        );
    }

    #[test]
    fn startup_log_mode_skips_tui_and_labels_non_tui_modes() {
        assert_eq!(
            StartupPlan::Cli {
                args: Vec::new(),
                config_path: None,
            }
            .startup_log_mode(),
            Some("cli")
        );
        assert_eq!(
            StartupPlan::Headless {
                host: None,
                config_path: None,
                listen: None,
            }
            .startup_log_mode(),
            Some("headless")
        );
        assert_eq!(
            StartupPlan::Tui {
                host: None,
                config_path: None,
                listen: None,
            }
            .startup_log_mode(),
            None
        );
    }

    #[test]
    fn startup_plan_rejects_old_mode_and_unknown_flags() {
        assert!(parse_startup_plan(&args(&["--api"])).is_err());
        assert!(parse_startup_plan(&args(&["--web"])).is_err());
        let error = parse_startup_plan(&args(&["--definitely-not-a-flag"]))
            .expect_err("unknown runtime flags should be rejected");
        assert!(error.contains("unknown option"));
    }

    #[test]
    fn startup_plan_allows_cli_owned_flags_and_forwards_config_path() {
        assert_eq!(
            parse_startup_plan(&args(&[
                "--config",
                "/tmp/octo-config.toml",
                "--parallel",
                "3",
                "--chunks",
                "2",
                "https://mega.nz/file/abc#key",
            ]))
            .unwrap(),
            StartupPlan::Cli {
                args: args(&[
                    "--parallel",
                    "3",
                    "--chunks",
                    "2",
                    "https://mega.nz/file/abc#key",
                ]),
                config_path: Some(PathBuf::from("/tmp/octo-config.toml")),
            }
        );
    }

    #[test]
    fn startup_plan_parses_ui_modes_and_attach_options() {
        assert_eq!(
            parse_startup_plan(&args(&["--tui"])).unwrap(),
            StartupPlan::Tui {
                host: None,
                config_path: None,
                listen: None,
            }
        );
        assert_eq!(
            parse_startup_plan(&args(&["--headless", "--host", "0.0.0.0"])).unwrap(),
            StartupPlan::Headless {
                host: Some("0.0.0.0".to_string()),
                config_path: None,
                listen: None,
            }
        );
        assert_eq!(
            parse_startup_plan(&args(&[
                "--ui",
                "tui",
                "--host",
                "127.0.0.1",
                "--tui-listen",
                "[::1]:9724",
            ]))
            .unwrap(),
            StartupPlan::Tui {
                host: Some("127.0.0.1".to_string()),
                config_path: None,
                listen: Some("[::1]:9724".parse().unwrap()),
            }
        );
        assert_eq!(
            parse_startup_plan(&args(&[
                "--tui-attach",
                "127.0.0.1:9724",
                "--api-key",
                "attach-secret",
            ]))
            .unwrap(),
            StartupPlan::Attach {
                addr: "127.0.0.1:9724".parse().unwrap(),
                config_path: None,
                api_key: Some(ApiKey::new("attach-secret").unwrap()),
            }
        );
    }

    #[test]
    fn startup_plan_rejects_missing_attach_api_key() {
        let error = parse_startup_plan(&args(&["--tui-attach", "127.0.0.1:9724", "--api-key"]))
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

        let config =
            load_attach_config(Some(&config_path), None).expect("attach config should load");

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

        let config = load_attach_config(
            Some(&config_path),
            Some(ApiKey::new("explicit-secret").expect("test API key")),
        )
        .expect("explicit key should be accepted");

        assert_eq!(
            config.api_key.as_ref().map(ApiKey::expose_secret),
            Some("explicit-secret")
        );
    }

    #[test]
    fn startup_plan_rejects_conflicting_modes_and_invalid_addresses() {
        let error = parse_startup_plan(&args(&["--tui", "--headless"]))
            .expect_err("conflicting aliases should reject");
        assert!(error.contains("conflicts"));

        let error = parse_startup_plan(&args(&["--headless", "--ui", "tui"]))
            .expect_err("mixed explicit/conflicting modes should reject");
        assert!(error.contains("conflicts"));

        let error = parse_startup_plan(&args(&[
            "--tui-attach",
            "127.0.0.1:9724",
            "--ui",
            "headless",
        ]))
        .expect_err("attach cannot run in headless mode");
        assert!(error.contains("requires TUI mode"));

        let error = parse_startup_plan(&args(&[
            "--tui-attach",
            "127.0.0.1:9724",
            "--tui-listen",
            "127.0.0.1:9725",
        ]))
        .expect_err("attach cannot listen");
        assert!(error.contains("cannot be combined"));

        assert!(
            parse_startup_plan(&args(&["--headless", "--tui-listen", "192.168.1.5:9724"])).is_err()
        );
        assert!(parse_startup_plan(&args(&["--tui-attach", "192.168.1.5:9724"])).is_err());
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
