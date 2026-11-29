{ self }:
{ config, lib, pkgs, ... }:
let
  cfg = config.programs.aswap;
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
  };
  config = mkIf cfg.enable {
    assertions = [
      { assertion = !(cfg.refreshOwner == true && cfg.syncHost != null); message = "aswap refreshOwner and syncHost are mutually exclusive"; }
      { assertion = cfg.autoswitch.claude.autoReset == "off"; message = "aswap autoswitch.claude.autoReset: usage-limit resets are only supported for Codex"; }
      { assertion = cfg.autoswitch.codex.autoReset == "off" || cfg.autoswitch.codex.enable; message = "aswap autoswitch.codex.autoReset needs autoswitch.codex.enable: the monitor sets the reset mode"; }
    ];
    home.packages = [ cfg.package ];
    xdg.configFile."aswap/sync-policy.json" = mkIf (cfg.syncProfiles != null) {
      text = builtins.toJSON cfg.syncProfiles;
    };
    xdg.configFile."aswap/config.toml" = mkIf cfg.retention.enable {
      source = (pkgs.formats.toml {}).generate "aswap-config.toml" {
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
      };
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
    }) cfg.shareClaudeAccess;
    systemd.user.timers = lib.mapAttrs' (user: share: lib.nameValuePair "aswap-share-${user}" {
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
