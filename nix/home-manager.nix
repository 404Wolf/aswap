{ self }:
{ config, lib, pkgs, ... }:
let
  cfg = config.programs.aswap;
  keepWeekly = cfg.agyKeepWeekly.mode != "off";
  inherit (lib) mkEnableOption mkOption types mkIf;
  # Same quoting rule as nixpkgs' systemd Exec argument helper: JSON quotes,
  # then escape systemd specifiers and environment expansion (no shell involved).
  escapeExecArg = arg: lib.replaceStrings [ "%" "$" ] [ "%%" "$$" ] (builtins.toJSON arg);
  providerOptions = { ... }: {
    options = {
      enable = mkEnableOption "the aswap account-selection monitor";
      resumePrompt = mkOption {
        type = types.nullOr types.str;
        default = "You were interrupted by a usage-limit account switch. Continue exactly where you left off.";
        description = "Follow-up prompt after a forced run --auto account switch; null disables it.";
      };
      threshold = mkOption {
        type = types.addCheck types.number (n: n >= 1 && n <= 100);
        default = 90;
        description = "Switch when any quota window reaches this percentage.";
      };
      prefer = mkOption {
        type = types.enum [ "headroom" "weekly-reset" ];
        default = "weekly-reset";
        description = "Rank eligible accounts by the soonest weekly reset (the default; new launches also move to an account whose weekly quota resets sooner), or by most headroom.";
      };
      resetSessionWindows = mkOption {
        type = types.bool;
        default = false;
        description = "Codex only, with autoReset: also redeem a reset when every usable account is out of its 5-hour window but still has weekly usage. Off: a reset needs every usable account out of weekly usage.";
      };
      autoReset = mkOption {
        type = types.enum [ "off" "dry-run" "on" ];
        default = "off";
        description = "Codex only, and only while this provider's monitor is enabled (enable = true). On the refresh owner, when every usable Codex account is out of weekly usage, redeem one earned usage-limit reset credit on the account whose quota comes back farthest away (it resets the account's eligible windows). The monitor redeems, and so does a `run --auto` session waiting with no account to go to; both use one reset lock and journal. dry-run only logs what it would reset. Every aswap on the refresh owner should be this version or newer: older builds read `on` as dry-run.";
      };
    };
  };
  # Writes an account's access token into another local user's Claude
  # credentials, replacing only claudeAiOauth: that user's Claude Code keeps
  # its MCP OAuth logins (mcpOAuth) in the same file, and copying the whole
  # file over them logged it out of every MCP server on each run.
  shareMerge = pkgs.writeText "aswap-share-merge.py" ''
    import json, sys

    source, current = sys.argv[1], sys.stdin.read()
    with open(source) as f:
        oauth = json.load(f)["claudeAiOauth"]
    # aswap stays the only refresher, so the refresh token never leaves it.
    oauth.pop("refreshToken", None)
    oauth.pop("refreshTokenExpiresAt", None)
    try:
        credentials = json.loads(current) if current.strip() else {}
    except ValueError:
        credentials = {}
    if not isinstance(credentials, dict):
        credentials = {}
    if credentials.get("claudeAiOauth") == oauth:
        sys.exit(0)
    credentials["claudeAiOauth"] = oauth
    print(json.dumps(credentials))
  '';
  shareScript = user: share: pkgs.writeShellScript "aswap-share-${user}" ''
    set -euo pipefail
    # sudo is setuid on NixOS, so it comes from the wrappers, not the store.
    export PATH=/run/wrappers/bin:$PATH
    source=$HOME/.local/share/aswap/profiles/claude/${share.account}/.credentials.json
    target=${lib.escapeShellArg share.credentials}
    current=$(sudo -n cat "$target" 2>/dev/null || true)
    merged=$(printf '%s' "$current" | ${pkgs.python3}/bin/python3 -I ${shareMerge} "$source")
    if [ -n "$merged" ]; then
      printf '%s' "$merged" \
        | sudo -n install -o ${lib.escapeShellArg user} -g ${lib.escapeShellArg share.group} -m 600 /dev/stdin "$target"
      echo "updated ${user} credentials"
    fi
  '';
  shareOptions = { name, ... }: {
    options = {
      account = mkOption {
        type = types.str;
        description = "aswap Claude account whose access token this user gets.";
      };
      credentials = mkOption {
        type = types.str;
        default = "/home/${name}/.claude/.credentials.json";
        description = "The user's Claude Code credentials file.";
      };
      group = mkOption {
        type = types.str;
        default = name;
        description = "Group that owns the credentials file.";
      };
    };
  };
  serviceFor = provider: settings: {
    Unit = {
      Description = "aswap ${provider} account-selection monitor";
      After = [ "network-online.target" ];
    };
    Service = {
      Type = "simple";
      UMask = "0077";
      ExecStartPre = (lib.optional (cfg.refreshOwner == true) "${cfg.package}/bin/aswap sync --owner")
        ++ (lib.optional (cfg.refreshOwner == false && cfg.syncHost == null) "${cfg.package}/bin/aswap sync --off")
        ++ (lib.optional (cfg.syncHost != null) "${cfg.package}/bin/aswap sync -- ${escapeExecArg cfg.syncHost}")
        ++ [
        "${cfg.package}/bin/aswap auto ${provider} threshold ${toString settings.threshold}"
        "${cfg.package}/bin/aswap auto ${provider} resume-prompt -- ${escapeExecArg (if settings.resumePrompt == null then "off" else settings.resumePrompt)}"
        "${cfg.package}/bin/aswap auto ${provider} prefer ${settings.prefer}"
      ] ++ (lib.optionals (provider == "codex") [
        "${cfg.package}/bin/aswap auto ${provider} reset ${settings.autoReset}"
        "${cfg.package}/bin/aswap auto ${provider} reset-session-windows ${if settings.resetSessionWindows then "on" else "off"}"
      ])
        ++ [
        "${cfg.package}/bin/aswap auto switch-interval ${toString cfg.switchIntervalSeconds}"
        "${cfg.package}/bin/aswap auto ${provider} on"
      ];
      ExecStart = "${cfg.package}/bin/aswap auto ${provider} watch";
      Restart = "on-failure";
      RestartSec = 60;
    };
    Install.WantedBy = [ "default.target" ];
  };
in {
  options.programs.aswap = {
    enable = mkEnableOption "aswap private account profiles";
    package = mkOption {
      type = types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      description = "The aswap package to install.";
    };
    pollIntervalSeconds = mkOption {
      type = types.nullOr (types.ints.between 60 86400);
      default = null;
      description = "Usage polling interval in seconds. Null leaves config.toml unmanaged unless retention is enabled; aswap defaults to 900 seconds. Claude retains its 300-second minimum between usage requests.";
    };
    autoswitch = {
      claude = mkOption { type = types.submodule providerOptions; default = {}; };
      codex = mkOption { type = types.submodule providerOptions; default = {}; };
    };
    switchIntervalSeconds = mkOption {
      type = types.ints.between 0 3600;
      default = 4;
      description = "Minimum seconds between account switches of all run --auto sessions sharing this aswap data directory, across providers, so a shared limit or reset moves them one at a time; 0 disables. Applied when an autoswitch monitor starts.";
    };
    retention = {
      enable = mkEnableOption "retention of finished aswap runtime views";
      minAge = mkOption {
        type = types.ints.unsigned;
        default = 172800;
        description = "Minimum age in seconds before a runtime view is eligible for garbage collection.";
      };
      archiveDir = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Absolute path for retained private state and conflicting transcripts. Null uses the archive directory in the aswap data store.";
      };
      legacyHomes = mkOption {
        type = types.attrsOf types.str;
        default = {};
        description = "Verified original homes for old runtime views, keyed by provider:label.";
      };
      dryRun = mkOption {
        type = types.bool;
        default = true;
        description = "Preview changes by default when invoking aswap gc.";
      };
      ioPressureLimit = mkOption {
        type = types.addCheck types.number (n: n >= 0 && n <= 100);
        default = 30;
        description = "Stop GC when Linux I/O pressure some avg10 exceeds this percentage.";
      };
    };
    refreshOwner = mkOption {
      type = types.nullOr types.bool;
      default = null;
      description = "True enables this refresh owner; false disables refresh without syncHost; null preserves CLI configuration.";
    };
    syncHost = mkOption {
      type = types.nullOr types.str;
      default = null;
      description = "SSH host alias for the refresh/usage owner; followers receive access-only auth.";
    };
    syncProfiles = mkOption {
      type = types.nullOr (types.submodule {
        options = {
          allow = mkOption {
            type = types.nullOr (types.listOf types.str);
            default = null;
            description = "Exact provider:label imports to permit; null permits all, [] permits none.";
          };
          deny = mkOption {
            type = types.listOf types.str;
            default = [];
            description = "Exact provider:label imports to exclude, even if allowed.";
          };
        };
      });
      default = null;
      example = { allow = [ "claude:personal" "codex:personal" ]; deny = []; };
      description = "Declarative sync import policy. Existing excluded local profiles block sync until manually removed while idle. Does not restrict local add/run or erase accounts.";
    };
    shareClaudeAccess = mkOption {
      type = types.attrsOf (types.submodule shareOptions);
      default = {};
      example = { trader.account = "work"; };
      description = ''
        Local users (by name) that get an account's Claude access token, never
        its refresh token, re-copied every 10 minutes. Only claudeAiOauth in
        their credentials file changes; their MCP logins stay. Needs
        passwordless sudo for cat and install.
      '';
    };
    waybar.enable = mkEnableOption "the custom/aswap Waybar module in mainBar";
    agyKeepWeekly = {
      mode = mkOption {
        type = types.enum [ "off" "dry-run" "on" ];
        default = "off";
        description = ''
          Agy weekly-window keeper. An agy account's Gemini weekly window
          only starts on its first request; once a day, on the one host
          named in `host`, the keeper sends a single minimal Gemini Flash
          prompt ("hi") to each account (aliases count once) whose weekly
          window isn't running, and to no other. At most one attempt per
          account per day; paid credits stay off. dry-run only checks and
          logs what it would send. Enable it on one host only.
        '';
      };
      host = mkOption {
        type = types.nullOr types.str;
        default = null;
        example = "host-a";
        description = "Host name (as /proc/sys/kernel/hostname reports it) of the one machine whose keeper may send; on any other host the keeper does nothing.";
      };
      machineId = mkOption {
        type = types.nullOr (types.strMatching "[0-9a-f]{32}");
        default = null;
        description = "That host's /etc/machine-id; required with a mode. The keeper sends only where both the host name and the machine id match, so a second machine with the same host name never sends.";
      };
      model = mkOption {
        type = types.str;
        default = "gemini-3.8-flash-low";
        description = "The Gemini Flash model the keeper asks; aswap refuses anything else.";
      };
      onCalendar = mkOption {
        type = types.str;
        default = "*-*-* 06:00:00 UTC";
        description = "When the daily check runs (systemd OnCalendar); a random delay of up to an hour is added.";
      };
    };
    agyRenewIdle = {
      enable = mkEnableOption ''
        the idle agy renewal timer. agy renews a login only while it runs, so
        an account no session ran for an hour has an aged-out access token
        and its quota is unknown. Every `onCalendar`, `aswap auto agy
        renew-idle` renews each agy login that expires within 20 minutes and
        that no session runs (agy's own prompt-free refresh, `agy models`;
        one at a time, at most one attempt per account per 10 minutes,
        doubling after each failure up to 4 hours), then
        reads its usage. A login received from a refresh owner is never
        renewed here. Off by default'';
      onCalendar = mkOption {
        type = types.str;
        default = "*:0/15";
        description = "When the renewal pass runs (systemd OnCalendar). Keep it under 20 minutes apart so every idle login stays live.";
      };
    };
    storage = {
      backend = mkOption {
        type = types.enum [ "fs" "postgres" ];
        default = "fs";
        description = ''
          Where account data is persisted. "fs" (the default) is the private
          file layout under $XDG_DATA_HOME/aswap. "postgres" makes a local
          Postgres database (see the flake's nixosModules.postgres) the
          durable copy, with credentials AES-256-GCM encrypted at rest. Only
          the refresh owner may use postgres; followers keep "fs" and sync
          access-only logins over SSH. Run `aswap storage migrate --to
          postgres` before switching an existing store.
        '';
      };
      url = mkOption {
        type = types.nullOr types.str;
        default = null;
        example = "host=/run/postgresql dbname=aswap";
        description = "Postgres connection string. Prefer peer authentication over the unix socket; it may only name a unix socket, loopback or a Tailscale address, and must not embed a password (it lands in the Nix store).";
      };
      keyFile = mkOption {
        type = types.nullOr types.str;
        default = null;
        example = "/run/secrets/aswap-storage-key";
        description = "Absolute path of the 256-bit storage key (64 hex digits, base64 or 32 raw bytes), owned by this user with mode 0600 or 0400, for example a sops-nix secret. aswap refuses to start without it.";
      };
      host = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Name recorded as the single refresh owner (default: the hostname).";
      };
      namespace = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Row namespace inside the database (default: main, and agy for a separate agy store).";
      };
    };
    autoUpdate = {
      enable = mkEnableOption ''
        zero-downtime self-update settings in aswap's config.toml. Off by
        default: Nix/Home Manager installs are managed declaratively in
        /nix/store, so in-place self-updates are refused unless a mutable
        standalone target_path is configured'';
      autoReexec = mkOption {
        type = types.bool;
        default = true;
        description = "Allow long-running monitor daemons (aswap auto <provider> watch) to re-exec cleanly between poll cycles when the on-disk binary changes.";
      };
      targetPath = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Optional absolute path to a mutable standalone aswap binary managed by `aswap update apply`.";
      };
      publicKeyEd25519 = mkOption {
        type = types.nullOr types.str;
        default = null;
        description = "Optional hex-encoded 32-byte Ed25519 public key required to verify candidate binaries before staging.";
      };
      healthcheckTimeoutSeconds = mkOption {
        type = types.addCheck types.int (n: n >= 1 && n <= 120);
        default = 10;
        description = "Timeout in seconds for pre-swap and post-swap healthcheck gates.";
      };
      keepBackups = mkOption {
        type = types.bool;
        default = true;
        description = "Keep `<target>.aswap-prev` for instant rollback.";
      };
    };
  };
  config = mkIf cfg.enable {
    assertions = [
      { assertion = !(cfg.refreshOwner == true && cfg.syncHost != null); message = "aswap refreshOwner and syncHost are mutually exclusive"; }
      { assertion = cfg.storage.backend == "fs" || (cfg.storage.url != null && cfg.storage.keyFile != null); message = "aswap storage.backend = \"postgres\" needs storage.url and storage.keyFile"; }
      { assertion = cfg.storage.backend == "fs" || (cfg.refreshOwner == true && cfg.syncHost == null); message = "aswap storage.backend = \"postgres\" is only for the single refresh owner (refreshOwner = true); followers keep the file store and sync over SSH"; }
      { assertion = cfg.storage.url == null || builtins.match ".*(password=|://[^/@]*:[^/@]*@).*" cfg.storage.url == null; message = "aswap storage.url must not embed a password (it would be world-readable in the Nix store); use peer authentication or a PGPASSFILE"; }
      { assertion = cfg.storage.keyFile == null || lib.hasPrefix "/" cfg.storage.keyFile; message = "aswap storage.keyFile must be an absolute path"; }
      { assertion = cfg.autoswitch.claude.autoReset == "off"; message = "aswap autoswitch.claude.autoReset: usage-limit resets are only supported for Codex"; }
      { assertion = cfg.autoswitch.codex.autoReset == "off" || cfg.autoswitch.codex.enable; message = "aswap autoswitch.codex.autoReset needs autoswitch.codex.enable: the monitor sets the reset mode"; }
      { assertion = cfg.agyKeepWeekly.mode == "off" || cfg.agyKeepWeekly.host != null; message = "aswap agyKeepWeekly.mode needs agyKeepWeekly.host: the one host whose keeper may send"; }
      { assertion = cfg.agyKeepWeekly.mode == "off" || cfg.agyKeepWeekly.machineId != null; message = "aswap agyKeepWeekly.mode needs agyKeepWeekly.machineId (that host's /etc/machine-id): two machines with the same host name must not both send"; }
      { assertion = builtins.match "gemini-[0-9]+(\\.[0-9]+)*-flash(-low|-medium|-high|-extra-low|-lite)?" cfg.agyKeepWeekly.model != null; message = "aswap agyKeepWeekly.model must be a Gemini Flash model, such as gemini-3.8-flash-low"; }
    ];
    home.packages = [ cfg.package ];
    xdg.configFile."aswap/sync-policy.json" = mkIf (cfg.syncProfiles != null) {
      text = builtins.toJSON cfg.syncProfiles;
    };
    xdg.configFile."aswap/config.toml" = mkIf (cfg.retention.enable || cfg.pollIntervalSeconds != null || cfg.autoUpdate.enable || cfg.storage.backend != "fs") {
      source = (pkgs.formats.toml {}).generate "aswap-config.toml" (lib.optionalAttrs (cfg.pollIntervalSeconds != null) {
        polling.interval_seconds = cfg.pollIntervalSeconds;
      } // lib.optionalAttrs (cfg.storage.backend != "fs") {
        storage = { backend = cfg.storage.backend; url = cfg.storage.url; key_file = cfg.storage.keyFile; }
          // lib.optionalAttrs (cfg.storage.host != null) { host = cfg.storage.host; }
          // lib.optionalAttrs (cfg.storage.namespace != null) { namespace = cfg.storage.namespace; };
      } // lib.optionalAttrs cfg.autoUpdate.enable {
        update = {
          enabled = true;
          auto_reexec = cfg.autoUpdate.autoReexec;
          healthcheck_timeout_secs = cfg.autoUpdate.healthcheckTimeoutSeconds;
          keep_backups = cfg.autoUpdate.keepBackups;
        } // lib.optionalAttrs (cfg.autoUpdate.targetPath != null) {
          target_path = cfg.autoUpdate.targetPath;
        } // lib.optionalAttrs (cfg.autoUpdate.publicKeyEd25519 != null) {
          public_key_ed25519 = cfg.autoUpdate.publicKeyEd25519;
        };
      } // lib.optionalAttrs cfg.retention.enable {
        retention = {
          enabled = true;
          min_age = cfg.retention.minAge;
          dry_run = cfg.retention.dryRun;
          io_pressure_limit = cfg.retention.ioPressureLimit;
        } // lib.optionalAttrs (cfg.retention.archiveDir != null) {
          archive_dir = cfg.retention.archiveDir;
        } // lib.optionalAttrs (cfg.retention.legacyHomes != {}) {
          legacy_homes = cfg.retention.legacyHomes;
        };
      });
    };
    systemd.user.services = lib.mapAttrs' (provider: settings:
      lib.nameValuePair "aswap-${provider}" (serviceFor provider settings)
    ) (lib.filterAttrs (_: settings: settings.enable) cfg.autoswitch)
    // lib.mapAttrs' (user: share: lib.nameValuePair "aswap-share-${user}" {
      Unit.Description = "Share the ${share.account} Claude access token with ${user}";
      Service = {
        Type = "oneshot";
        UMask = "0077";
        ExecStart = "${shareScript user share}";
      };
    }) cfg.shareClaudeAccess
    // lib.optionalAttrs cfg.agyRenewIdle.enable {
      aswap-agy-renew-idle = {
        Unit = {
          Description = "aswap agy idle login renewal (no model prompt)";
          After = [ "network-online.target" ];
        };
        Service = {
          Type = "oneshot";
          UMask = "0077";
          # Like every agy command, this opens the agy store that
          # [stores.agy] in aswap's config.toml names.
          ExecStart = "${cfg.package}/bin/aswap auto agy renew-idle";
          # Each renewal is bounded (agy::RENEW_DEADLINE), one at a time.
          TimeoutStartSec = "10min";
        };
      };
    }
    // lib.optionalAttrs keepWeekly {
      aswap-agy-keep-weekly = {
        Unit = {
          Description = "aswap agy weekly-window keeper (one minimal Flash prompt per idle account per day)";
          After = [ "network-online.target" ];
        };
        Service = {
          Type = "oneshot";
          UMask = "0077";
          ExecStartPre = [
            "${cfg.package}/bin/aswap auto agy keep-weekly-host ${escapeExecArg cfg.agyKeepWeekly.host}"
            "${cfg.package}/bin/aswap auto agy keep-weekly-machine-id ${cfg.agyKeepWeekly.machineId}"
            "${cfg.package}/bin/aswap auto agy keep-weekly-model ${escapeExecArg cfg.agyKeepWeekly.model}"
            "${cfg.package}/bin/aswap auto agy keep-weekly ${cfg.agyKeepWeekly.mode}"
          ];
          # Like every agy command, this opens the agy store that
          # [stores.agy] in aswap's config.toml names; no extra environment.
          ExecStart = "${cfg.package}/bin/aswap auto agy keep-weekly-run";
          # A prompt is bounded at 90 s; a run with several idle accounts
          # pauses 30 s between them.
          TimeoutStartSec = "30min";
        };
      };
    };
    systemd.user.timers = lib.optionalAttrs cfg.agyRenewIdle.enable {
      aswap-agy-renew-idle = {
        Unit.Description = "Renew idle aswap agy logins";
        Timer = {
          OnCalendar = cfg.agyRenewIdle.onCalendar;
          Persistent = true;
        };
        Install.WantedBy = [ "timers.target" ];
      };
    } // lib.optionalAttrs keepWeekly {
      aswap-agy-keep-weekly = {
        Unit.Description = "Daily aswap agy weekly-window check";
        Timer = {
          OnCalendar = cfg.agyKeepWeekly.onCalendar;
          Persistent = true;
          RandomizedDelaySec = "1h";
        };
        Install.WantedBy = [ "timers.target" ];
      };
    } // lib.mapAttrs' (user: share: lib.nameValuePair "aswap-share-${user}" {
      Unit.Description = "Re-share the ${share.account} Claude access token with ${user} every 10 minutes";
      Timer = {
        OnBootSec = "1min";
        OnUnitActiveSec = "10min";
      };
      Install.WantedBy = [ "timers.target" ];
    }) cfg.shareClaudeAccess;
    programs.waybar.settings = mkIf cfg.waybar.enable {
      mainBar."custom/aswap" = {
        exec = "${cfg.package}/bin/aswap waybar";
        return-type = "json";
        restart-interval = 30;
        escape = true;
        tooltip = true;
      };
    };
    # Provider homes and credential files are never managed here.
  };
}
