# Postgres for aswap on the single refresh owner (instantfill-vm).
#
# Only the refresh owner's aswap uses this database: followers (dev-wolf,
# laptops) keep their file store and receive access-only logins over SSH,
# and aswap itself refuses a second refresh owner host in the database.
#
# What this module sets up:
#   * a database owned by one role, the Unix user that runs aswap, with
#     peer authentication over the local unix socket (no password exists);
#   * nothing else may connect: PUBLIC loses CONNECT and schema rights, and
#     pg_hba rejects every other user and database pair for that database;
#   * no TCP listener beyond loopback unless `tailscale.enable`, and then
#     only on the Tailscale address with scram-sha-256, opened in the
#     firewall on tailscale0 alone;
#   * a boot-time check that the storage key (for example a sops-nix
#     secret) exists, belongs to that user and is mode 0600 or 0400.
#
# Credentials are AES-256-GCM encrypted by aswap before they reach the
# database, so a pg_dump or a filesystem backup holds only ciphertext. Back
# the key up separately (it is the sops secret); without it the encrypted
# rows cannot be read.
#
# Matching Home Manager settings for that user:
#   programs.aswap = {
#     refreshOwner = true;
#     storage = {
#       backend = "postgres";
#       url = "host=/run/postgresql dbname=aswap";
#       keyFile = config.sops.secrets.aswap-storage-key.path;
#     };
#   };
# then, once: `aswap storage migrate --to postgres --dry-run`, the same
# without --dry-run, and `aswap storage verify`.
{ config, lib, pkgs, ... }:
let
  cfg = config.services.aswap-postgres;
  inherit (lib) mkEnableOption mkOption mkIf types;
  pg = config.services.postgresql.package;
  ident = name: "\"" + lib.replaceStrings [ "\"" ] [ "\"\"" ] name + "\"";
  db = ident cfg.database;
  role = ident cfg.user;
in {
  options.services.aswap-postgres = {
    enable = mkEnableOption "a local Postgres database for aswap's refresh owner";
    user = mkOption {
      type = types.strMatching "[a-z_][a-z0-9_-]*";
      example = "wolf";
      description = "Unix user that runs aswap; it becomes the database role (peer authentication) and must own the key file.";
    };
    database = mkOption {
      type = types.strMatching "[a-z_][a-z0-9_]*";
      default = "aswap";
      description = "Database name.";
    };
    keyFile = mkOption {
      type = types.str;
      example = "/run/secrets/aswap-storage-key";
      description = ''
        Absolute path of the 256-bit storage encryption key: 64 hex digits,
        base64 of 32 bytes, or 32 raw bytes. Typically a sops-nix secret with
        owner = the aswap user and mode = "0400". Generate one with
        `head -c32 /dev/urandom | base64`.
      '';
    };
    tailscale = {
      enable = mkEnableOption "connections over Tailscale (scram-sha-256), in addition to the unix socket";
      address = mkOption {
        type = types.nullOr types.str;
        default = null;
        example = "100.101.102.103";
        description = "This machine's Tailscale address to listen on.";
      };
      allowedCidrs = mkOption {
        type = types.listOf types.str;
        default = [ "100.64.0.0/10" ];
        description = "Tailscale client ranges allowed to authenticate (narrow this to single /32s where possible).";
      };
      port = mkOption {
        type = types.port;
        default = 5432;
        description = "TCP port, opened on tailscale0 only.";
      };
    };
  };

  config = mkIf cfg.enable {
    assertions = [
      { assertion = lib.hasPrefix "/" cfg.keyFile && !(lib.hasPrefix "/nix/store" cfg.keyFile);
        message = "services.aswap-postgres.keyFile must be an absolute path outside the Nix store (the store is world-readable)"; }
      { assertion = !cfg.tailscale.enable || cfg.tailscale.address != null;
        message = "services.aswap-postgres.tailscale.enable needs tailscale.address"; }
      { assertion = !cfg.tailscale.enable || config.services.tailscale.enable;
        message = "services.aswap-postgres.tailscale.enable needs services.tailscale.enable"; }
      { assertion = builtins.all (c: lib.hasPrefix "100." c || lib.hasPrefix "fd7a:115c:a1e0:" c) cfg.tailscale.allowedCidrs;
        message = "services.aswap-postgres.tailscale.allowedCidrs must stay inside the tailnet (100.64.0.0/10 or fd7a:115c:a1e0::/48)"; }
      { assertion = config.users.users ? ${cfg.user};
        message = "services.aswap-postgres.user must be a declared user"; }
    ];

    services.postgresql = {
      enable = true;
      enableTCPIP = cfg.tailscale.enable;
      settings = {
        listen_addresses = lib.mkForce (if cfg.tailscale.enable
          then "localhost,${cfg.tailscale.address}"
          else "");
        port = cfg.tailscale.port;
        password_encryption = "scram-sha-256";
        # Bound connection lifetime problems from a stuck client.
        idle_in_transaction_session_timeout = "60s";
      };
      ensureDatabases = [ cfg.database ];
      ensureUsers = [ { name = cfg.user; } ];
      # First match wins: this database admits its own role only.
      # (postgres itself stays admitted for the setup unit below.)
      authentication = lib.mkBefore (''
        local ${cfg.database} ${cfg.user} peer
        local ${cfg.database} postgres peer
        local ${cfg.database} all reject
      '' + lib.concatMapStrings (cidr: ''
        host ${cfg.database} ${cfg.user} ${cidr} scram-sha-256
      '') (lib.optionals cfg.tailscale.enable cfg.tailscale.allowedCidrs) + ''
        host ${cfg.database} all 0.0.0.0/0 reject
        host ${cfg.database} all ::/0 reject
      '');
    };

    # Ownership and least privilege, re-applied on every boot.
    systemd.services.aswap-postgres-setup = {
      description = "Restrict the aswap database to its role";
      after = [ "postgresql.service" ] ++ lib.optional (config.systemd.services ? postgresql-setup) "postgresql-setup.service";
      requires = [ "postgresql.service" ];
      wantedBy = [ "multi-user.target" ];
      serviceConfig = {
        Type = "oneshot";
        RemainAfterExit = true;
        User = "postgres";
        Group = "postgres";
      };
      path = [ pg ];
      script = ''
        set -eu
        psql -v ON_ERROR_STOP=1 -d postgres <<'SQL'
        ALTER DATABASE ${db} OWNER TO ${role};
        REVOKE ALL ON DATABASE ${db} FROM PUBLIC;
        GRANT CONNECT, TEMPORARY ON DATABASE ${db} TO ${role};
        SQL
        psql -v ON_ERROR_STOP=1 -d ${lib.escapeShellArg cfg.database} <<'SQL'
        REVOKE ALL ON SCHEMA public FROM PUBLIC;
        ALTER SCHEMA public OWNER TO ${role};
        SQL
      '';
    };

    # Fail loudly at boot (not silently at first use) if the key is unsafe.
    # aswap performs the same check itself and refuses to start.
    systemd.services.aswap-storage-key-check = {
      description = "Check the aswap storage key's ownership and mode";
      wantedBy = [ "multi-user.target" ];
      # sops-nix installs secrets during activation, before units start.
      after = [ "local-fs.target" ];
      serviceConfig = { Type = "oneshot"; RemainAfterExit = true; };
      path = [ pkgs.coreutils ];
      script = ''
        set -eu
        key=${lib.escapeShellArg cfg.keyFile}
        if [ ! -f "$key" ]; then
          echo "aswap storage key $key is missing" >&2; exit 1
        fi
        owner=$(stat -L -c %U "$key")
        mode=$(stat -L -c %a "$key")
        if [ "$owner" != ${lib.escapeShellArg cfg.user} ]; then
          echo "aswap storage key $key must be owned by ${cfg.user}, not $owner" >&2; exit 1
        fi
        case "$mode" in
          600|400|200) ;;
          *) echo "aswap storage key $key has mode $mode; require 0600 or 0400" >&2; exit 1 ;;
        esac
      '';
    };

    networking.firewall.interfaces.tailscale0.allowedTCPPorts =
      lib.optional cfg.tailscale.enable cfg.tailscale.port;
  };
}
