{
  description = "aswap: private account profiles for Claude Code and Codex CLI";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  inputs.home-manager = {
    url = "github:nix-community/home-manager";
    inputs.nixpkgs.follows = "nixpkgs";
  };
  outputs = { self, nixpkgs, home-manager }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      eachSystem = nixpkgs.lib.genAttrs systems;
      pkgsFor = system: import nixpkgs { inherit system; };
      packageFor = system:
        let pkgs = pkgsFor system;
        in pkgs.rustPlatform.buildRustPackage {
          pname = "aswap";
          version = "0.2.2-preview.agy.12";
          src = pkgs.lib.cleanSource ./.;
          cargoLock.lockFile = ./Cargo.lock;
          # `aswap --version` names the source revision (build.rs).
          ASWAP_SOURCE_REV = self.shortRev or self.dirtyShortRev or "dirty";
          # nixpkgs' cargoSetupHook sets LIBSQLITE3_SYS_USE_PKG_CONFIG=1
          # (NixOS/nixpkgs 44cddf92c4), which overrides rusqlite's "bundled"
          # feature and links the system SQLite instead.
          nativeBuildInputs = [ pkgs.pkg-config ];
          buildInputs = [ pkgs.sqlite pkgs.zstd ];
          # Use the system libzstd on nixpkgs revisions without a zstd-sys hook.
          ZSTD_SYS_USE_PKG_CONFIG = "1";
          nativeCheckInputs = [ pkgs.python3 ];
          preCheck = ''
            aswapTestRoot=$(mktemp -d)
            export HOME="$aswapTestRoot/home"
            export XDG_DATA_HOME="$aswapTestRoot/data"
            export XDG_CONFIG_HOME="$aswapTestRoot/config"
            export XDG_CACHE_HOME="$aswapTestRoot/cache"
            export CLAUDE_CONFIG_DIR="$aswapTestRoot/claude"
            export CODEX_HOME="$aswapTestRoot/codex"
            mkdir -p "$HOME" "$CLAUDE_CONFIG_DIR" "$CODEX_HOME"
            unset ANTHROPIC_API_KEY ANTHROPIC_AUTH_TOKEN CLAUDE_CODE_OAUTH_TOKEN OPENAI_API_KEY CODEX_API_KEY
          '';
          postCheck = ''rm -rf "$aswapTestRoot"'';
          meta = {
            description = "Private account profiles for Claude Code and Codex CLI";
            license = pkgs.lib.licenses.mit;
            mainProgram = "aswap";
            platforms = pkgs.lib.platforms.linux;
          };
        };
    in {
      packages = eachSystem (system: { default = packageFor system; aswap = packageFor system; });
      apps = eachSystem (system: {
        default = { type = "app"; program = "${self.packages.${system}.default}/bin/aswap"; meta.description = "Manage isolated provider accounts"; };
      });
      devShells = eachSystem (system: let pkgs = pkgsFor system; in {
        default = pkgs.mkShell {
          packages = with pkgs; [ cargo rustc rustfmt clippy gitleaks pkg-config python3 ];
          buildInputs = [ pkgs.zstd ];
          ZSTD_SYS_USE_PKG_CONFIG = "1";
          shellHook = ''
            git config --local core.hooksPath .githooks
            echo "aswap: secret-scanning commit/push hooks installed"
          '';
        };
      });
      homeManagerModules.default = import ./nix/home-manager.nix { inherit self; };
      # Postgres for the single refresh owner (see nix/nixos-postgres.nix).
      nixosModules.postgres = import ./nix/nixos-postgres.nix;
      checks = eachSystem (system:
        let
          pkgs = pkgsFor system;
          package = self.packages.${system}.default;
          hm = home-manager.lib.homeManagerConfiguration {
            inherit pkgs;
            modules = [
              self.homeManagerModules.default
              {
                home.username = "synthetic";
                home.homeDirectory = "/home/synthetic";
                home.stateVersion = "26.05";
                programs.waybar.enable = true;
                programs.waybar.settings.mainBar.modules-right = [ "custom/aswap" ];
                programs.aswap = {
                  enable = true;
                  refreshOwner = true;
                  autoswitch.claude.enable = true;
                  autoswitch.claude.resumePrompt = ''synthetic "quotes" $HOME %n'';
                  autoswitch.codex.enable = true;
                  autoswitch.codex.resumePrompt = null;
                  switchIntervalSeconds = 0;
                  waybar.enable = true;
                };
              }
            ];
          };
          hmPeer = home-manager.lib.homeManagerConfiguration {
            inherit pkgs;
            modules = [ self.homeManagerModules.default {
              home.username = "synthetic";
              home.homeDirectory = "/home/synthetic";
              home.stateVersion = "26.05";
              programs.aswap = {
                enable = true; syncHost = "synthetic-owner"; autoswitch.claude.enable = true;
                pollIntervalSeconds = 1800;
                autoswitch.codex = { enable = true; autoReset = "dry-run"; };
                syncProfiles = { allow = [ "claude:personal" "codex:personal" ]; deny = [ "codex:personal" ]; };
                retention = { enable = true; minAge = 3600; archiveDir = "/home/synthetic/retained"; ioPressureLimit = 24.5; };
                agyKeepWeekly = { mode = "dry-run"; host = "synthetic-host"; machineId = "0123456789abcdef0123456789abcdef"; };
                agyRenewIdle.enable = true;
              };
            } ];
          };
          hmStorage = home-manager.lib.homeManagerConfiguration {
            inherit pkgs;
            modules = [ self.homeManagerModules.default {
              home.username = "synthetic";
              home.homeDirectory = "/home/synthetic";
              home.stateVersion = "26.05";
              programs.aswap = {
                enable = true;
                refreshOwner = true;
                storage = {
                  backend = "postgres";
                  url = "host=/run/postgresql dbname=aswap";
                  keyFile = "/run/secrets/aswap-storage-key";
                  host = "instantfill-vm";
                };
              };
            } ];
          };
          vm = nixpkgs.lib.nixosSystem {
            inherit system;
            modules = [ self.nixosModules.postgres {
              boot.loader.grub.enable = false;
              fileSystems."/" = { device = "none"; fsType = "tmpfs"; };
              system.stateVersion = "26.05";
              users.users.synthetic = { isNormalUser = true; };
              services.tailscale.enable = true;
              services.aswap-postgres = {
                enable = true;
                user = "synthetic";
                keyFile = "/run/secrets/aswap-storage-key";
                tailscale = { enable = true; address = "100.101.102.103"; allowedCidrs = [ "100.90.1.2/32" ]; };
              };
            } ];
          };
          vmLocal = nixpkgs.lib.nixosSystem {
            inherit system;
            modules = [ self.nixosModules.postgres {
              boot.loader.grub.enable = false;
              fileSystems."/" = { device = "none"; fsType = "tmpfs"; };
              system.stateVersion = "26.05";
              users.users.synthetic = { isNormalUser = true; };
              services.aswap-postgres = { enable = true; user = "synthetic"; keyFile = "/run/secrets/aswap-storage-key"; };
            } ];
          };
          hmPolicyOnly = home-manager.lib.homeManagerConfiguration {
            inherit pkgs;
            modules = [ self.homeManagerModules.default {
              home.username = "synthetic";
              home.homeDirectory = "/home/synthetic";
              home.stateVersion = "26.05";
              programs.aswap = { enable = true; syncProfiles.allow = []; };
            } ];
          };
        in {
          tests = package;
          clippy = package.overrideAttrs (old: {
            pname = "aswap-clippy";
            nativeBuildInputs = (old.nativeBuildInputs or []) ++ [ pkgs.clippy ];
            buildPhase = ''
              runHook preBuild
              cargo clippy --offline --locked --all-targets -- -D warnings
              runHook postBuild
            '';
            doCheck = false;
            installPhase = "touch $out";
          });
          fmt = pkgs.runCommand "aswap-fmt" { nativeBuildInputs = [ pkgs.cargo pkgs.rustfmt ]; } ''
            cd ${self}
            cargo fmt --all --check
            touch $out
          '';
          gitleaks = pkgs.runCommand "aswap-gitleaks" { nativeBuildInputs = [ pkgs.gitleaks ]; } ''
            cd ${self}
            gitleaks dir --redact --no-banner .
            touch $out
          '';
          nixos-postgres =
            let
              pgCfg = vm.config.services.postgresql;
              hba = pgCfg.authentication;
              storageToml = builtins.fromTOML (builtins.readFile hmStorage.config.xdg.configFile."aswap/config.toml".source);
            in
            assert pgCfg.enable;
            assert pgCfg.settings.listen_addresses == "localhost,100.101.102.103";
            assert vmLocal.config.services.postgresql.settings.listen_addresses == "";
            assert vm.config.networking.firewall.interfaces.tailscale0.allowedTCPPorts == [ 5432 ];
            assert vmLocal.config.networking.firewall.interfaces.tailscale0.allowedTCPPorts == [ ];
            assert pkgs.lib.hasInfix "local aswap synthetic peer" hba;
            assert pkgs.lib.hasInfix "local aswap all reject" hba;
            assert pkgs.lib.hasInfix "host aswap synthetic 100.90.1.2/32 scram-sha-256" hba;
            assert pkgs.lib.hasInfix "host aswap all 0.0.0.0/0 reject" hba;
            assert builtins.elem "aswap" pgCfg.ensureDatabases;
            assert pkgs.lib.hasInfix "REVOKE ALL ON DATABASE" vm.config.systemd.services.aswap-postgres-setup.script;
            assert pkgs.lib.hasInfix "require 0600 or 0400" vm.config.systemd.services.aswap-storage-key-check.script;
            assert storageToml.storage == {
              backend = "postgres"; url = "host=/run/postgresql dbname=aswap";
              key_file = "/run/secrets/aswap-storage-key"; host = "instantfill-vm";
            };
            pkgs.runCommand "aswap-nixos-postgres" { } "touch $out";
          home-manager = assert builtins.elem package hm.config.home.packages;
            assert !(hm.config.xdg.configFile ? "aswap/sync-policy.json");
            assert !(hm.config.xdg.configFile ? "aswap/config.toml");
            assert hmPolicyOnly.config.xdg.configFile."aswap/sync-policy.json".text == builtins.toJSON { allow = []; deny = []; };
            assert !(hmPolicyOnly.config.systemd.user.services ? aswap-claude);
            assert builtins.fromJSON hmPeer.config.xdg.configFile."aswap/sync-policy.json".text == {
              allow = [ "claude:personal" "codex:personal" ]; deny = [ "codex:personal" ];
            };
            assert hm.config.systemd.user.services.aswap-claude.Service.UMask == "0077";
            assert hm.config.systemd.user.services.aswap-codex.Service.RestartSec == 60;
            assert pkgs.lib.hasInfix " sync --owner" (builtins.head hm.config.systemd.user.services.aswap-claude.Service.ExecStartPre);
            assert pkgs.lib.hasInfix " sync -- " (builtins.head hmPeer.config.systemd.user.services.aswap-claude.Service.ExecStartPre);
            assert pkgs.lib.hasInfix "synthetic-owner" (builtins.head hmPeer.config.systemd.user.services.aswap-claude.Service.ExecStartPre);
            assert pkgs.lib.hasInfix " resume-prompt -- " (builtins.elemAt hm.config.systemd.user.services.aswap-claude.Service.ExecStartPre 2);
            assert pkgs.lib.hasInfix "$$HOME %%n" (builtins.elemAt hm.config.systemd.user.services.aswap-claude.Service.ExecStartPre 2);
            assert pkgs.lib.hasInfix "off" (builtins.elemAt hm.config.systemd.user.services.aswap-codex.Service.ExecStartPre 2);
            assert pkgs.lib.hasSuffix " prefer weekly-reset" (builtins.elemAt hm.config.systemd.user.services.aswap-claude.Service.ExecStartPre 3);
            # Codex usage resets are opt-in (default off); Claude has none.
            assert pkgs.lib.hasSuffix " auto codex reset off" (builtins.elemAt hm.config.systemd.user.services.aswap-codex.Service.ExecStartPre 4);
            assert pkgs.lib.hasSuffix " auto codex reset dry-run" (builtins.elemAt hmPeer.config.systemd.user.services.aswap-codex.Service.ExecStartPre 4);
            # 5-hour-only exhaustion never spends a reset unless opted in.
            assert pkgs.lib.hasSuffix " auto codex reset-session-windows off" (builtins.elemAt hm.config.systemd.user.services.aswap-codex.Service.ExecStartPre 5);
            assert !(builtins.any (pkgs.lib.hasInfix " reset ") hm.config.systemd.user.services.aswap-claude.Service.ExecStartPre);
            assert pkgs.lib.hasSuffix " auto codex on" (pkgs.lib.last hm.config.systemd.user.services.aswap-codex.Service.ExecStartPre);
            assert builtins.any (pkgs.lib.hasSuffix " auto switch-interval 0") hm.config.systemd.user.services.aswap-codex.Service.ExecStartPre;
            assert builtins.any (pkgs.lib.hasSuffix " auto switch-interval 4") hmPeer.config.systemd.user.services.aswap-claude.Service.ExecStartPre;
            # The agy weekly-window keeper is opt-in: no unit at all by default.
            assert !(hm.config.systemd.user.services ? aswap-agy-keep-weekly);
            assert !(hm.config.systemd.user.timers ? aswap-agy-keep-weekly);
            assert hmPeer.config.systemd.user.timers.aswap-agy-keep-weekly.Timer.Persistent;
            assert hmPeer.config.systemd.user.services.aswap-agy-keep-weekly.Service.ExecStartPre == [
              "${package}/bin/aswap auto agy keep-weekly-host \"synthetic-host\""
              "${package}/bin/aswap auto agy keep-weekly-machine-id 0123456789abcdef0123456789abcdef"
              "${package}/bin/aswap auto agy keep-weekly-model \"gemini-3.8-flash-low\""
              "${package}/bin/aswap auto agy keep-weekly dry-run"
            ];
            assert pkgs.lib.hasSuffix " auto agy keep-weekly-run" (toString hmPeer.config.systemd.user.services.aswap-agy-keep-weekly.Service.ExecStart);
            # The idle agy renewal timer is opt-in too.
            assert !(hm.config.systemd.user.timers ? aswap-agy-renew-idle);
            assert !(hm.config.systemd.user.services ? aswap-agy-renew-idle);
            assert hmPeer.config.systemd.user.timers.aswap-agy-renew-idle.Timer.OnCalendar == "*:0/15";
            assert pkgs.lib.hasSuffix " auto agy renew-idle" (toString hmPeer.config.systemd.user.services.aswap-agy-renew-idle.Service.ExecStart);
            assert hm.config.programs.waybar.settings.mainBar."custom/aswap".return-type == "json";
            pkgs.runCommand "aswap-home-manager" { nativeBuildInputs = [ pkgs.python3 ]; } ''
              python3 - ${hmPeer.config.xdg.configFile."aswap/config.toml".source} <<'PY'
              import sys, tomllib
              with open(sys.argv[1], "rb") as config:
                  settings = tomllib.load(config)
                  assert settings["polling"] == {"interval_seconds": 1800}
                  assert settings["retention"] == {
                      "enabled": True, "min_age": 3600, "archive_dir": "/home/synthetic/retained",
                      "dry_run": True, "io_pressure_limit": 24.5,
                  }
              PY
              touch "$out"
            '';
        });
    };
}
