{
  config,
  lib,
  pkgs,
  ...
}: let
  cfg = config.services.octo-dl;
  stateDir = "/var/lib/octo-dl";
  configPath = toString cfg.configFile;
  managedConfig = cfg.manageConfig;
  apiKeyFile = if cfg.apiKeyFile == null then "" else toString cfg.apiKeyFile;
  environmentFile =
    if cfg.environmentFile == null
    then []
    else [cfg.environmentFile];
in {
  options.services.octo-dl = {
    enable = lib.mkEnableOption "octo-dl MEGA download service";

    package = lib.mkOption {
      type = lib.types.package;
      description = "The octo-dl package to use.";
    };

    manageConfig = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = ''
        Whether the NixOS module should keep `${configPath}` aligned with the
        NixOS options for API host/port and download settings.

        When enabled, the module preserves any existing `[credentials]` block,
        `credentials.saved_session`, and `api.api_key`, while rewriting the managed `[api]` and
        `[download]` fields on each start. It also writes that API key to
        `${stateDir}/api-key` as mode 0640 for the service user and group.
        Home Manager, or another user session, should export that path as
        `OCTO_API_KEY_FILE` so `octo-tui` can attach.
      '';
    };

    configFile = lib.mkOption {
      type = lib.types.path;
      default = "${stateDir}/config.toml";
      description = ''
        Path to config.toml.

        By default the module manages this file so that `[api]` and `[download]`
        match the NixOS options below. Existing credentials and API key are
        preserved across restarts. Set `manageConfig = false` to manage the file
        yourself.
      '';
    };

    environmentFile = lib.mkOption {
      type = lib.types.nullOr lib.types.path;
      default = null;
      description = ''
        Optional environment file loaded by systemd. This is the recommended
        way to provide `MEGA_EMAIL`, `MEGA_PASSWORD`, and optional `MEGA_MFA`
        without storing secrets in the Nix store.
      '';
    };

    apiKeyFile = lib.mkOption {
      type = lib.types.nullOr lib.types.path;
      default = null;
      description = ''
        Optional file containing the API key to write into `${configPath}`.
        When unset, the module preserves any existing key in the config file,
        and octo-dl will auto-generate one on first start if none exists.
      '';
    };

    downloadDir = lib.mkOption {
      type = lib.types.path;
      default = "/var/lib/octo-dl/downloads";
      description = "Directory where downloads are stored.";
    };

    user = lib.mkOption {
      type = lib.types.str;
      default = "octo-dl";
      description = "User account under which the service runs.";
    };

    group = lib.mkOption {
      type = lib.types.str;
      default = "octo-dl";
      description = "Group under which the service runs.";
    };

    chunksPerFile = lib.mkOption {
      type = lib.types.ints.positive;
      default = 2;
      description = "Number of parallel chunks per file.";
    };

    megaChunksPerRequest = lib.mkOption {
      type = lib.types.ints.positive;
      default = 8;
      description = "Maximum adjacent MEGA chunks fetched per HTTP request.";
    };

    concurrentFiles = lib.mkOption {
      type = lib.types.ints.positive;
      default = 4;
      description = "Number of concurrent file downloads.";
    };

    forceOverwrite = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = "Whether to overwrite existing files.";
    };

    cleanupOnError = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = "Whether to delete resume artifacts after recoverable errors.";
    };

    duplicatePolicy = lib.mkOption {
      type = lib.types.enum ["skip" "rename" "overwrite"];
      default = "skip";
      description = "Policy when a destination file already exists (`skip`, `rename`, or `overwrite`).";
    };

    minFreeBytes = lib.mkOption {
      type = lib.types.ints.unsigned;
      default = 0;
      description = "Minimum free bytes required on the download filesystem (`0` disables the guard).";
    };

    maxDownloadBytesPerSec = lib.mkOption {
      type = lib.types.nullOr lib.types.ints.positive;
      default = null;
      description = "Optional global download bandwidth limit in bytes/sec (`null` for unlimited).";
    };

    startStaged = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = "Whether newly added links enter the Link Grabber staging queue before starting.";
    };

    watch = {
      dir = lib.mkOption {
        type = lib.types.nullOr lib.types.path;
        default = null;
        description = "Optional watch folder polled for dropped `.dlc`, `.urls`, and `.txt` files.";
      };

      pollIntervalSecs = lib.mkOption {
        type = lib.types.ints.positive;
        default = 2;
        description = "Watch folder polling interval in seconds (also provides two-tick write debouncing).";
      };

      startStaged = lib.mkOption {
        type = lib.types.bool;
        default = false;
        description = "Whether links imported from the watch folder enter the staged queue.";
      };

      deleteProcessed = lib.mkOption {
        type = lib.types.bool;
        default = false;
        description = "Delete processed watch-folder files instead of moving them into `processed/`.";
      };
    };

    archives = {
      autoExtract = lib.mkOption {
        type = lib.types.bool;
        default = false;
        description = "Automatically extract `.7z`, `.rar`, `.zip`, and `.tar.*` archives when packages complete.";
      };

      deleteAfterExtract = lib.mkOption {
        type = lib.types.bool;
        default = false;
        description = "Opt-in deletion of source archive volumes after extraction succeeds.";
      };

      extractIntoSubfolder = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = "Extract each archive into a sibling subfolder named after its stem.";
      };

      maxExtractedBytes = lib.mkOption {
        type = lib.types.ints.unsigned;
        default = 17179869184;
        description = "Maximum cumulative extracted bytes per archive (`0` disables the byte cap).";
      };

      maxCompressionRatio = lib.mkOption {
        type = lib.types.ints.unsigned;
        default = 100;
        description = "Maximum extracted-to-compressed ratio per archive (`0` disables the ratio guard).";
      };
    };

    web = {
      enable = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = ''
          Whether to publish the loopback remote TUI attach stream with the API.

          When false, octo-dl still runs in headless API mode using the
          configured `[api]` host and port, but does not expose the remote TUI
          attach stream.
        '';
      };

      host = lib.mkOption {
        type = lib.types.str;
        default = "127.0.0.1";
        description = "Loopback bind address for the remote-TUI/API server.";
      };

      port = lib.mkOption {
        type = lib.types.port;
        default = 9723;
        description = "Port for the remote-TUI/API server.";
      };

      openFirewall = lib.mkOption {
        type = lib.types.bool;
        default = false;
        description = "Whether to open the remote-TUI/API port in the firewall.";
      };
    };
  };

  config = lib.mkIf cfg.enable {
    users.groups.${cfg.group} = {};

    users.users.${cfg.user} = {
      isSystemUser = true;
      group = cfg.group;
      home = cfg.downloadDir;
      createHome = true;
    };

    networking.firewall.allowedTCPPorts = lib.mkIf cfg.web.openFirewall [cfg.web.port];

    assertions = [
      {
        assertion = !cfg.web.enable || lib.hasPrefix "127." cfg.web.host || cfg.web.host == "::1";
        message = "services.octo-dl.web.host must be loopback when services.octo-dl.web.enable is true.";
      }
    ];

    systemd.services.octo-dl = let
      listenHost =
        if lib.hasInfix ":" cfg.web.host
        then "[${cfg.web.host}]"
        else cfg.web.host;
      manageConfigScript = ''
        toml_quote() {
          local value="$1"
          value=''${value//\\/\\\\}
          value=''${value//\"/\\\"}
          printf '"%s"' "$value"
        }

        read_toml_value() {
          local section="$1"
          local key="$2"
          local file="$3"

          [ -f "$file" ] || return 1

          ${pkgs.gawk}/bin/awk -v section="$section" -v key="$key" '
            /^\[/ {
              in_section = ($0 == "[" section "]")
              next
            }
            in_section && $0 ~ "^[[:space:]]*" key "[[:space:]]*=" {
              sub(/^[[:space:]]*[^=]+=[[:space:]]*/, "", $0)
              print
              exit
            }
          ' "$file"
        }

        extract_preserved_sections() {
          local file="$1"
          [ -f "$file" ] || return 0

          ${pkgs.gawk}/bin/awk '
            /^\[\[/ {
              keep = ($0 ~ /^\[\[notifications(\.|\]\])/ || $0 ~ /^\[\[download\.speed_schedule\]\]/)
            }
            /^\[[^[]/ {
              keep = ($0 ~ /^\[notifications(\.|\])/)
            }
            keep { print }
          ' "$file"
        }

        umask 077
        mkdir -p "$(dirname "$OCTO_CONFIG_PATH")"
        if [ -n "$OCTO_WATCH_DIR" ]; then
          mkdir -p "$OCTO_WATCH_DIR"
          chown ${cfg.user}:${cfg.group} "$OCTO_WATCH_DIR"
        fi
        had_config=false
        [ -f "$OCTO_CONFIG_PATH" ] && had_config=true

        encrypted="$(read_toml_value credentials encrypted "$OCTO_CONFIG_PATH" || true)"
        email="$(read_toml_value credentials email "$OCTO_CONFIG_PATH" || true)"
        password="$(read_toml_value credentials password "$OCTO_CONFIG_PATH" || true)"
        mfa="$(read_toml_value credentials mfa "$OCTO_CONFIG_PATH" || true)"
        saved_session="$(read_toml_value credentials saved_session "$OCTO_CONFIG_PATH" || true)"
        saved_session_email="$(read_toml_value credentials.saved_session email "$OCTO_CONFIG_PATH" || true)"
        saved_session_value="$(read_toml_value credentials.saved_session session "$OCTO_CONFIG_PATH" || true)"
        api_key="$(read_toml_value api api_key "$OCTO_CONFIG_PATH" || true)"
        archive_passwords_encrypted="$(read_toml_value archives passwords_encrypted "$OCTO_CONFIG_PATH" || true)"
        archive_passwords="$(read_toml_value archives passwords "$OCTO_CONFIG_PATH" || true)"
        preserved_sections="$(extract_preserved_sections "$OCTO_CONFIG_PATH" || true)"

        encrypted=''${encrypted:-false}
        if { [ -z "$email" ] || [ "$email" = '""' ]; } && [ -n "''${MEGA_EMAIL:-}" ]; then
          email="$(toml_quote "$MEGA_EMAIL")"
          encrypted=false
        fi
        if { [ -z "$password" ] || [ "$password" = '""' ]; } && [ -n "''${MEGA_PASSWORD:-}" ]; then
          password="$(toml_quote "$MEGA_PASSWORD")"
          encrypted=false
        fi
        mfa=''${mfa:-\"\"}
        if { [ -z "$mfa" ] || [ "$mfa" = '""' ]; } && [ -n "''${MEGA_MFA:-}" ]; then
          mfa="$(toml_quote "$MEGA_MFA")"
        fi

        email=''${email:-\"\"}
        password=''${password:-\"\"}

        if $had_config && { [ "$email" = '""' ] || [ "$password" = '""' ]; } \
          && [ -z "''${MEGA_EMAIL:-}" ] && [ -z "''${MEGA_PASSWORD:-}" ]; then
          echo "Refusing to rewrite $OCTO_CONFIG_PATH with empty credentials." >&2
          echo "Set MEGA_EMAIL/MEGA_PASSWORD, or restore the existing [credentials] block first." >&2
          exit 1
        fi

        if [ -n "$OCTO_API_KEY_FILE" ] && [ -f "$OCTO_API_KEY_FILE" ]; then
          api_key="$(toml_quote "$(tr -d '\n' < "$OCTO_API_KEY_FILE")")"
        fi

        force_overwrite=false
        cleanup_on_error=false
        [ "$OCTO_FORCE_OVERWRITE" = "true" ] && force_overwrite=true
        [ "$OCTO_CLEANUP_ON_ERROR" = "true" ] && cleanup_on_error=true

        config_tmp="$(mktemp "$(dirname "$OCTO_CONFIG_PATH")/.octo-dl-config.XXXXXX")"
        trap 'rm -f "$config_tmp"' EXIT
        {
          printf '%s\n' '[credentials]'
          printf 'encrypted = %s\n' "$encrypted"
          printf 'email = %s\n' "$email"
          printf 'password = %s\n' "$password"
          printf 'mfa = %s\n' "$mfa"
          if [ -n "$saved_session" ]; then
            printf 'saved_session = %s\n' "$saved_session"
          fi
          printf '\n'
          if [ -z "$saved_session" ] \
            && { [ -n "$saved_session_email" ] || [ -n "$saved_session_value" ]; }; then
            printf '%s\n' '[credentials.saved_session]'
            printf 'email = %s\n' "$saved_session_email"
            printf 'session = %s\n' "$saved_session_value"
            printf '\n'
          fi
          printf '%s\n' '[api]'
          printf 'host = %s\n' "$(toml_quote "$OCTO_API_HOST")"
          printf 'port = %s\n' "$OCTO_API_PORT"
          if [ -n "$api_key" ]; then
            printf 'api_key = %s\n' "$api_key"
          fi
          printf '\n'
          printf '%s\n' '[download]'
          printf 'path = %s\n' "$(toml_quote "$OCTO_DOWNLOAD_DIR")"
          printf 'chunks_per_file = %s\n' "$OCTO_CHUNKS_PER_FILE"
          printf 'mega_chunks_per_request = %s\n' "$OCTO_MEGA_CHUNKS_PER_REQUEST"
          printf 'concurrent_files = %s\n' "$OCTO_CONCURRENT_FILES"
          printf 'force_overwrite = %s\n' "$force_overwrite"
          printf 'duplicate_policy = %s\n' "$(toml_quote "$OCTO_DUPLICATE_POLICY")"
          printf 'cleanup_on_error = %s\n' "$cleanup_on_error"
          printf 'min_free_bytes = %s\n' "$OCTO_MIN_FREE_BYTES"
          if [ -n "$OCTO_MAX_DOWNLOAD_BYTES_PER_SEC" ]; then
            printf 'max_download_bytes_per_sec = %s\n' "$OCTO_MAX_DOWNLOAD_BYTES_PER_SEC"
          fi
          printf 'start_staged = %s\n' "$OCTO_START_STAGED"
          printf '\n'
          printf '%s\n' '[watch]'
          if [ -n "$OCTO_WATCH_DIR" ]; then
            printf 'dir = %s\n' "$(toml_quote "$OCTO_WATCH_DIR")"
          fi
          printf 'poll_interval_secs = %s\n' "$OCTO_WATCH_POLL_INTERVAL_SECS"
          printf 'start_staged = %s\n' "$OCTO_WATCH_START_STAGED"
          printf 'delete_processed = %s\n' "$OCTO_WATCH_DELETE_PROCESSED"
          printf '\n'
          printf '%s\n' '[archives]'
          printf 'auto_extract = %s\n' "$OCTO_ARCHIVE_AUTO_EXTRACT"
          printf 'delete_after_extract = %s\n' "$OCTO_ARCHIVE_DELETE_AFTER_EXTRACT"
          printf 'extract_into_subfolder = %s\n' "$OCTO_ARCHIVE_EXTRACT_INTO_SUBFOLDER"
          printf 'max_extracted_bytes = %s\n' "$OCTO_ARCHIVE_MAX_EXTRACTED_BYTES"
          printf 'max_compression_ratio = %s\n' "$OCTO_ARCHIVE_MAX_COMPRESSION_RATIO"
          if [ -n "$archive_passwords_encrypted" ]; then
            printf 'passwords_encrypted = %s\n' "$archive_passwords_encrypted"
          fi
          if [ -n "$archive_passwords" ]; then
            printf 'passwords = %s\n' "$archive_passwords"
          fi
          printf '\n'
          if [ -n "$preserved_sections" ]; then
            printf '%s\n' "$preserved_sections"
          fi
        } > "$config_tmp"

        chown ${cfg.user}:${cfg.group} "$config_tmp"
        chmod 600 "$config_tmp"
        mv -f "$config_tmp" "$OCTO_CONFIG_PATH"
        trap - EXIT

        # Interactive clients read this file through OCTO_API_KEY_FILE. The
        # service config stays private because it also holds MEGA credentials.
        raw_api_key="$api_key"
        case "$raw_api_key" in
          \"*\")
            raw_api_key="''${raw_api_key#\"}"
            raw_api_key="''${raw_api_key%\"}"
            ;;
        esac
        if [ -n "$raw_api_key" ]; then
          api_key_export="${stateDir}/api-key"
          printf '%s\n' "$raw_api_key" > "$api_key_export"
          chown ${cfg.user}:${cfg.group} "$api_key_export"
          chmod 640 "$api_key_export"
        fi
      '';
    in {
      description = "octo-dl MEGA download service";
      after = ["network-online.target"];
      wants = ["network-online.target"];
      wantedBy = ["multi-user.target"];

      environment = {
        RUST_LOG = lib.mkDefault "info";
        OCTO_API_PORT = toString cfg.web.port;
        OCTO_API_HOST = cfg.web.host;
        OCTO_DOWNLOAD_DIR = toString cfg.downloadDir;
        OCTO_CHUNKS_PER_FILE = toString cfg.chunksPerFile;
        OCTO_MEGA_CHUNKS_PER_REQUEST = toString cfg.megaChunksPerRequest;
        OCTO_CONCURRENT_FILES = toString cfg.concurrentFiles;
        OCTO_FORCE_OVERWRITE = lib.boolToString cfg.forceOverwrite;
        OCTO_DUPLICATE_POLICY = cfg.duplicatePolicy;
        OCTO_CLEANUP_ON_ERROR = lib.boolToString cfg.cleanupOnError;
        OCTO_MIN_FREE_BYTES = toString cfg.minFreeBytes;
        OCTO_MAX_DOWNLOAD_BYTES_PER_SEC =
          if cfg.maxDownloadBytesPerSec == null
          then ""
          else toString cfg.maxDownloadBytesPerSec;
        OCTO_START_STAGED = lib.boolToString cfg.startStaged;
        OCTO_WATCH_DIR =
          if cfg.watch.dir == null
          then ""
          else toString cfg.watch.dir;
        OCTO_WATCH_POLL_INTERVAL_SECS = toString cfg.watch.pollIntervalSecs;
        OCTO_WATCH_START_STAGED = lib.boolToString cfg.watch.startStaged;
        OCTO_WATCH_DELETE_PROCESSED = lib.boolToString cfg.watch.deleteProcessed;
        OCTO_ARCHIVE_AUTO_EXTRACT = lib.boolToString cfg.archives.autoExtract;
        OCTO_ARCHIVE_DELETE_AFTER_EXTRACT = lib.boolToString cfg.archives.deleteAfterExtract;
        OCTO_ARCHIVE_EXTRACT_INTO_SUBFOLDER = lib.boolToString cfg.archives.extractIntoSubfolder;
        OCTO_ARCHIVE_MAX_EXTRACTED_BYTES = toString cfg.archives.maxExtractedBytes;
        OCTO_ARCHIVE_MAX_COMPRESSION_RATIO = toString cfg.archives.maxCompressionRatio;
        OCTO_CONFIG_PATH = configPath;
        OCTO_API_KEY_FILE = apiKeyFile;
      };

      preStart = lib.optionalString managedConfig manageConfigScript;

      serviceConfig = {
        Type = "simple";
        User = cfg.user;
        Group = cfg.group;
        StateDirectory = "octo-dl";
        PermissionsStartOnly = managedConfig;
        WorkingDirectory = cfg.downloadDir;
        ExecStart = lib.escapeShellArgs (
          [(lib.getExe cfg.package) "--headless" "--config" configPath]
          ++ lib.optional cfg.web.enable "--tui-listen"
          ++ lib.optional cfg.web.enable "${listenHost}:${toString cfg.web.port}"
        );
        EnvironmentFile = environmentFile;
        Restart = "on-failure";
        RestartSec = 10;
        UMask = "0077";
      };
    };
  };
}
