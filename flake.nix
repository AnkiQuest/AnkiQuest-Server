{
  description = "Gamification server for self-hosted Anki sync";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

    # The dev shell, formatter and pinned toolchains of every AnkiQuest
    # repository.
    ankiquest-dev = {
      url = "github:AnkiQuest/Infra";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = {
    self,
    nixpkgs,
    ankiquest-dev,
  }: let
    lib = nixpkgs.lib;
    forAllSystems = f: lib.genAttrs ankiquest-dev.lib.systems (system: f nixpkgs.legacyPackages.${system});
    # build.rs bundles web/ with esbuild and builds the translation module for
    # wasm32-unknown-unknown, which nixpkgs' rustc supports; wasm-ld links it.
    webBuild = pkgs: {
      CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_LINKER = "${pkgs.buildPackages.lld}/bin/wasm-ld";
    };
    # The Art release ankiquest-art.json pins (AnkiQuest/Infra bumps it): the
    # package's build stages its masters, manifest and poses into art/, where
    # build.rs reads them through crates/art's MASTERS. No submodule; the
    # flake's source has never the masters, so the pin's hashes select the
    # fixed-output fetches. The release comes from the repository the pin
    # names, AnkiQuest/<name>; a pin from before it named one means
    # AnkiQuest-Art.
    artPin = builtins.fromJSON (builtins.readFile ./ankiquest-art.json);
    artRepository = let
      repository = artPin.repository or "AnkiQuest/AnkiQuest-Art";
    in
      assert lib.assertMsg (builtins.match "AnkiQuest/[A-Za-z0-9_-][A-Za-z0-9._-]*" repository != null)
      "ankiquest-art.json names an invalid repository ${repository}"; repository;
    artAsset = pkgs: name:
      pkgs.fetchurl {
        url = "https://github.com/${artRepository}/releases/download/${artPin.tag}/${name}";
        sha256 = artPin.assets.${name};
      };
  in {
    inherit (ankiquest-dev) formatter;

    packages = forAllSystems (pkgs: {
      default = pkgs.rustPlatform.buildRustPackage ({
          pname = "ankiquest";
          version = "0.1.0";
          src = lib.cleanSource self;
          cargoLock.lockFile = ./Cargo.lock;
          nativeBuildInputs = [pkgs.esbuild pkgs.pkg-config pkgs.unzip];
          buildInputs = [pkgs.sqlite pkgs.zstd];
          # Resolve SQLite from the same Nix closure that runs the package.
          env.LIBSQLITE3_SYS_USE_PKG_CONFIG = "1";
          # The pinned Art release's masters and manifest, unpacked where
          # build.rs reads them; the derivation gets them from the fetches,
          # not from the source tree (art/ is gitignored and staged only for
          # builds against a checkout). The build phase already runs in the
          # unpacked source root, and sourceRoot is only a relative path
          # there, so the paths are relative to the working directory.
          preBuild = ''
            mkdir -p art
            ${pkgs.unzip}/bin/unzip -qo ${artAsset pkgs "masters.zip"} -d art
            cp ${artAsset pkgs "manifest.json"} art/manifest.json
            cp ${artAsset pkgs "poses.json"} art/poses.json
          '';
          doCheck = false;
          meta.mainProgram = "ankiquest";
        }
        // webBuild pkgs);
    });

    # AnkiQuest/Infra's server shell: the pinned Rust with the wasm32 and
    # Android targets, esbuild, wasm-ld, Node, SQLite, Python and Gradle.
    devShells = forAllSystems (pkgs: {
      default = ankiquest-dev.devShells.${pkgs.stdenv.hostPlatform.system}.server;
    });

    # NixOS VM tests of the module.
    checks.x86_64-linux = lib.genAttrs ["admin-backup" "donation-store"] (name:
      import ./tests/nixos/${name}.nix {
        pkgs = nixpkgs.legacyPackages.x86_64-linux;
        inherit self;
      });

    nixosModules.default = {
      config,
      lib,
      pkgs,
      ...
    }: let
      cfg = config.services.ankiquest;
      store = config.services.ankiquest-donation-store;
      donationSocket = "/run/ankiquest-donation.sock";
      # The worker runs where the donated files are merged: on this server, or on
      # the donation store that keeps them instead.
      serverMerges = cfg.enable && cfg.donations && cfg.donationStore == null;
      donationWorkers = serverMerges || store.enable;
      donationUnits = lib.optional serverMerges "ankiquest-donation.socket";
      # A merge at the size limits peaked at 475 MB. A store, which runs on a
      # machine chosen for the files, gives its workers room above that; a
      # server merging on its own host keeps the smaller limit. The memory
      # filesystem (610 MiB) counts against MemoryMax as well.
      workerAddressSpaceMiB =
        if store.enable
        then 1024
        else 512;
      donationWorker = pkgs.pkgsStatic.rustPlatform.buildRustPackage {
        pname = "ankiquest-donation-worker";
        version = "0.1.0";
        src = lib.cleanSource self;
        cargoLock.lockFile = ./Cargo.lock;
        nativeBuildInputs = [pkgs.pkgsStatic.buildPackages.pkg-config];
        buildInputs = [pkgs.pkgsStatic.zstd];
        # nixpkgs asks for the system SQLite. Build the bundled one, as the tests use.
        preBuild = "export LIBSQLITE3_SYS_USE_PKG_CONFIG=0";
        cargoBuildFlags = ["-p" "ankiquest-donation-history" "--bin" "ankiquest-donation-worker"];
        doCheck = false;
      };
      donationRoot = pkgs.runCommand "ankiquest-donation-root" {} ''
        # systemd mounts these before starting the worker. The store root
        # is read-only, so mount points must already exist.
        mkdir -p "$out"/{dev,proc,run,sys,tmp,var/tmp,work}
        cp ${donationWorker}/bin/ankiquest-donation-worker "$out/worker"
      '';
      syncMount = "/run/ankiquest-sync";
      withToken = lib.filterAttrs (_: u: u.tokenFile != null) cfg.users;
      withOAuth = lib.filterAttrs (name: c: lib.elem name ["google" "github" "gitlab"] && c != null) cfg.oauth;
      configFile = pkgs.writeText "ankiquest.json" (builtins.toJSON {
        addr = "127.0.0.1:${toString cfg.port}";
        sync_base =
          if cfg.syncBase == null
          then null
          else syncMount;
        state_dir = "/var/lib/ankiquest";
        ntfy = cfg.ntfy;
        week_timezone = cfg.weekTimezone;
        week_rollover_hour = cfg.weekRolloverHour;
        competition_start_date = cfg.competitionStartDate;
        review_weighting = cfg.reviewWeighting;
        log_retention_days = cfg.logRetentionDays;
        streak_minutes = cfg.streakMinutes;
        device_idle_days = cfg.deviceIdleDays;
        private_site = cfg.privateSite;
        registration = cfg.registration;
        terms = cfg.terms;
        donations = cfg.donations;
        donation_storage_limit_bytes = cfg.donationStorageLimitBytes;
        donations_without_account = cfg.donationsWithoutAccount;
        donations_without_account_limit_bytes = cfg.donationsWithoutAccountLimitBytes;
        donation_store = cfg.donationStore;
        devs = cfg.devs;
        configured_tokens = cfg.configuredTokens;
        privacy = lib.filterAttrs (_: value: value != null) cfg.privacy;
        oauth = lib.mapAttrs (name: c:
          {
            client_id = c.clientId;
            client_secret_file = "/run/credentials/ankiquest.service/oauth-${name}";
          }
          // lib.optionalAttrs ((c.baseUrl or null) != null) {base_url = c.baseUrl;})
        withOAuth;
        report_email =
          if cfg.reportEmail == null
          then null
          else {
            inherit (cfg.reportEmail) to from;
            account_id = cfg.reportEmail.accountId;
            token_file = "/run/credentials/ankiquest.service/report-email-token";
            hour_utc = cfg.reportEmail.hourUtc;
          };
        site_trust_proxy = cfg.domain != null;
        site_password_file =
          if cfg.sitePasswordFile == null
          then null
          else "/run/credentials/ankiquest.service/site-password";
        public_url =
          if cfg.domain == null
          then null
          else "https://${cfg.domain}";
        users =
          lib.mapAttrs (name: u: {
            display = u.display;
            ntfy_topic = u.ntfyTopic;
            token_file =
              if u.tokenFile == null
              then null
              else "/run/credentials/ankiquest.service/token-${name}";
          })
          cfg.users;
      });
      oauthClient = extra:
        lib.types.nullOr (lib.types.submodule {
          options =
            {
              clientId = lib.mkOption {
                type = lib.types.str;
                description = "Client ID of the OAuth app.";
              };
              clientSecretFile = lib.mkOption {
                type = lib.types.str;
                example = "/run/secrets/ankiquest-oauth";
                description = "Runtime file with the app's client secret. Loaded with systemd credentials; the secret never enters the Nix store.";
              };
            }
            // extra;
        });
      user = lib.types.submodule {
        options = {
          display = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            default = null;
          };
          ntfyTopic = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            default = null;
            description = "ntfy topic for this player's notifications. Ends up in the world-readable store.";
          };
          tokenFile = lib.mkOption {
            type = lib.types.nullOr lib.types.str;
            default = null;
            description = "File holding a token this player signs in with. Needs configuredTokens = \"enabled\".";
          };
        };
      };
    in {
      imports = [
        (lib.mkRemovedOptionModule ["services" "ankiquest" "remindHour"] "Reminders are personal now; set them at /community#reminders.")
      ];
      options.services.ankiquest = {
        enable = lib.mkEnableOption "ankiquest";
        package = lib.mkOption {
          type = lib.types.package;
          default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
        };
        port = lib.mkOption {
          type = lib.types.port;
          default = 8097;
        };
        domain = lib.mkOption {
          type = lib.types.nullOr lib.types.str;
          default = null;
          description = "Serve through nginx with ACME on this domain.";
        };
        registration = lib.mkEnableOption "self-service accounts: anyone can sign up with a username and password, and sign in from the website, the add-on and the app";
        terms = lib.mkEnableOption "terms of use at /terms, which players accept when they sign up; existing players are asked by the app. Set privacy.operator and privacy.contact first";
        donations = lib.mkEnableOption "review data donations: players upload their Anki review exports to this server, which keeps them in its state directory (docs/server.md)";
        donationStorageLimitBytes = lib.mkOption {
          type = lib.types.ints.unsigned;
          default = 10 * 1024 * 1024 * 1024;
          description = "Total logical bytes for donations and in-flight reservations. 0 pauses new uploads without deleting existing files.";
        };
        donationsWithoutAccount = lib.mkEnableOption "review data donations from devices that aren't signed in, which prove ownership with a retraction code. Needs donations (docs/server.md)";
        donationsWithoutAccountLimitBytes = lib.mkOption {
          type = lib.types.ints.unsigned;
          default = 2 * 1024 * 1024 * 1024;
          description = "The part of donationStorageLimitBytes that donations without an account may use.";
        };
        donationStore = lib.mkOption {
          type = lib.types.nullOr lib.types.str;
          default = null;
          example = "/run/ankiquest-store/store.sock";
          description = ''
            Unix socket of a donation store (services.ankiquest-donation-store,
            possibly on another machine through a tunnel) that keeps the donated
            files instead of this host. The server can connect when the socket's
            group is ankiquest-donation. While it can't be reached, uploads answer
            503 and deletions wait (docs/server.md).
          '';
        };
        devs = lib.mkOption {
          type = lib.types.listOf lib.types.str;
          default = [];
          example = ["hill"];
          description = "Players who can open the dev console at /dev: announcements to everyone or to groups, statistics and recent errors. Names listed here cannot be taken by a new sign-up, so create a self-service account before listing it.";
        };
        oauth = lib.mkOption {
          description = "Sign-in with Google, GitHub and GitLab. Each is offered once configured; the callback is https://<domain>/auth/oauth/<provider>/callback. New accounts also need registration.";
          default = {};
          type = lib.types.submodule {
            options = {
              google = lib.mkOption {
                type = oauthClient {};
                default = null;
              };
              github = lib.mkOption {
                type = oauthClient {};
                default = null;
              };
              gitlab = lib.mkOption {
                type = oauthClient {
                  baseUrl = lib.mkOption {
                    type = lib.types.nullOr lib.types.str;
                    default = null;
                    example = "https://gitlab.example.com";
                    description = "A self-hosted GitLab instead of gitlab.com.";
                  };
                };
                default = null;
              };
            };
          };
        };
        privacy = lib.mkOption {
          description = "Who runs this server, shown on the /privacy notice.";
          default = {};
          type = lib.types.submodule {
            options = {
              operator = lib.mkOption {
                type = lib.types.nullOr lib.types.str;
                default = null;
                description = "The person or organisation responsible for the data.";
              };
              contact = lib.mkOption {
                type = lib.types.nullOr lib.types.str;
                default = null;
                description = "Email address for privacy requests.";
              };
              hosting = lib.mkOption {
                type = lib.types.nullOr lib.types.str;
                default = null;
                description = "Who hosts the server, for example \"Hetzner Online GmbH, Gunzenhausen, Germany\".";
              };
              proxy = lib.mkOption {
                type = lib.types.nullOr lib.types.str;
                default = null;
                example = "Cloudflare, Inc., USA";
                description = "The company whose proxy all traffic to the server passes through.";
              };
              donation_storage = lib.mkOption {
                type = lib.types.nullOr lib.types.str;
                default = null;
                example = "on hardware the operator runs in Germany";
                description = "Where donated review data is stored, when that isn't on the server itself. Name no host or address.";
              };
              imprint = lib.mkOption {
                type = lib.types.nullOr lib.types.str;
                default = null;
                description = "URL of a legal notice (Impressum) served elsewhere. Leave it unset to serve the notice from `address` at /legal-notice.";
              };
              address = lib.mkOption {
                type = lib.types.nullOr lib.types.str;
                default = null;
                example = "Example Street 1\n12345 Example Town\nGermany";
                description = "The operator's postal address, one line each. With it, the server serves its legal notice at /legal-notice from operator, address and contact.";
              };
            };
          };
        };
        reportEmail = lib.mkOption {
          description = "A daily email when new player reports came in, sent with Cloudflare Email Sending. It says how many and to run `ankiquest-admin reports`, nothing more. Off while null.";
          default = null;
          type = lib.types.nullOr (lib.types.submodule {
            options = {
              to = lib.mkOption {
                type = lib.types.nonEmptyListOf lib.types.str;
                description = "Recipients. On the Workers Free plan, only verified destination addresses of the account.";
              };
              from = lib.mkOption {
                type = lib.types.str;
                example = "reports@example.org";
                description = "Sender, on a domain onboarded to Email Sending.";
              };
              accountId = lib.mkOption {
                type = lib.types.str;
                description = "Cloudflare account that sends the email.";
              };
              tokenFile = lib.mkOption {
                type = lib.types.str;
                example = "/run/secrets/ankiquest-report-email";
                description = "Runtime file with a Cloudflare API token that may send email (Email Sending: Edit). Loaded with systemd credentials; the token never enters the Nix store.";
              };
              hourUtc = lib.mkOption {
                type = lib.types.ints.between 0 23;
                default = 8;
                description = "UTC hour from which the day's email goes out.";
              };
            };
          });
        };
        privateSite = lib.mkOption {
          type = lib.types.bool;
          default = false;
          description = "Require a community password or player token to view all site pages and data.";
        };
        sitePasswordFile = lib.mkOption {
          type = lib.types.nullOr lib.types.str;
          default = null;
          example = "/run/secrets/ankiquest-site-password";
          description = "Runtime file with the shared read-only site password. Loaded with systemd credentials; the secret never enters the Nix store.";
        };
        syncBase = lib.mkOption {
          type = lib.types.nullOr lib.types.str;
          default = null;
          example = "/var/lib/private/anki-sync-server";
          description = "SYNC_BASE of a self-hosted Anki sync server to read reviews from, instead of or besides uploads.";
        };
        ntfy = lib.mkOption {
          type = lib.types.nullOr lib.types.str;
          default = null;
          example = "https://ntfy.sh";
          description = "ntfy server to push reminders through. The service may not reach loopback or private addresses, so this must be a public server.";
        };
        weekTimezone = lib.mkOption {
          type = lib.types.str;
          default = "UTC";
          example = "Europe/Berlin";
          description = "Time zone of the shared leaderboard week, which runs Monday to Sunday for every player.";
        };
        weekRolloverHour = lib.mkOption {
          type = lib.types.ints.between 0 23;
          default = 12;
          description = "Local hour in weekTimezone at which the leaderboard switches weeks on Mondays. The default, 12:00 UTC, is Monday 00:00 in UTC-12, the last time zone to reach Monday. A player's Anki days count toward the week of their own date either way.";
        };
        competitionStartDate = lib.mkOption {
          type = lib.types.nullOr lib.types.str;
          default = null;
          description = "Optional YYYY-MM-DD competition start date. Null uses the earliest available review history.";
        };
        reviewWeighting = lib.mkOption {
          type = lib.types.enum ["flat" "diminishing"];
          default = "flat";
          description = "How review XP is weighted. \"flat\" pays every answer its full rate, with 6 XP learning and relearning steps. \"diminishing\" pays 9 XP learning steps and halves the XP of each further answer of the same card on the same day. XP is recalculated from history, so changing this rewrites past XP.";
        };
        logRetentionDays = lib.mkOption {
          type = lib.types.ints.unsigned;
          default = 90;
          description = "Days to keep the server log in the state database. 0 keeps it forever. `ankiquest-admin set log_retention_days` overrides it at runtime.";
        };
        streakMinutes = lib.mkOption {
          type = lib.types.ints.between 0 1440;
          default = 0;
          description = "Review minutes an Anki day needs to count toward the streak. 0 lets any review count. A change applies to past days too. `ankiquest-admin set streak_minutes` overrides it at runtime.";
        };
        deviceIdleDays = lib.mkOption {
          type = lib.types.ints.unsigned;
          default = 0;
          description = "Days a device may go unused before it is signed out. 0 keeps devices signed in forever.";
        };
        users = lib.mkOption {
          type = lib.types.attrsOf user;
          default = {};
          description = "Players, keyed by name.";
        };
        configuredTokens = lib.mkOption {
          type = lib.types.enum ["disabled" "enabled"];
          default = "disabled";
          description = ''
            Whether players in `users` sign in with a `tokenFile`: a user base declared in
            this configuration. Off by default; players then make accounts and sign in with
            a password or a provider.
          '';
        };
      };

      options.services.ankiquest-donation-store = {
        enable = lib.mkEnableOption "a donation store, which keeps the files of review data donations for an AnkiQuest server (services.ankiquest.donationStore)";
        package = lib.mkOption {
          type = lib.types.package;
          default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
        };
        stateDir = lib.mkOption {
          type = lib.types.str;
          default = "/var/lib/ankiquest-donation-store";
          description = "Where the store keeps its database and the donated files. Put it on an encrypted volume.";
        };
        socket = lib.mkOption {
          type = lib.types.str;
          default = "/run/ankiquest-donation-store/store.sock";
          description = "The socket the store listens on, for members of the ankiquest-donation group.";
        };
        storageLimitBytes = lib.mkOption {
          type = lib.types.ints.unsigned;
          default = 10 * 1024 * 1024 * 1024;
          description = "Total logical bytes for the donated files and in-flight reservations.";
        };
      };

      config = lib.mkMerge [
        # The workers, the store and the server's link to a store share this group.
        (lib.mkIf ((cfg.enable && (cfg.donations || cfg.donationStore != null)) || store.enable) {
          users.groups.ankiquest-donation = {};
        })

        (lib.mkIf donationWorkers {
          # The HTTP service cannot create namespaces. Only the manager starts
          # workers, each with a fresh root and a single accepted connection.
          systemd.sockets.ankiquest-donation = {
            wantedBy = ["sockets.target"];
            listenStreams = [donationSocket];
            socketConfig = {
              Accept = true;
              SocketMode = "0660";
              SocketGroup = "ankiquest-donation";
              MaxConnections = 2;
              RemoveOnStop = true;
            };
          };
          systemd.services."ankiquest-donation@" = {
            serviceConfig = {
              ExecStart = "/worker --socket";
              RootDirectory = donationRoot;
              WorkingDirectory = "/work";
              # Input, previous history, unpacked snapshot and output.
              TemporaryFileSystem = "/work:rw,nosuid,nodev,noexec,size=610M,mode=1777";
              ReadWritePaths = ["/work"];
              StandardInput = "socket";
              StandardOutput = "inherit";
              StandardError = "null";
              DynamicUser = true;
              # The default is the unit's name, which the socket's group has.
              User = "ankiquest-donation-worker";
              # Workers share a user, so each gets its own process list.
              PrivatePIDs = true;
              PrivateNetwork = true;
              PrivateIPC = true;
              PrivateDevices = true;
              ProtectHome = true;
              ProtectSystem = "strict";
              NoNewPrivileges = true;
              CapabilityBoundingSet = "";
              RestrictNamespaces = true;
              RestrictRealtime = true;
              RestrictSUIDSGID = true;
              LockPersonality = true;
              MemoryDenyWriteExecute = true;
              SystemCallArchitectures = "native";
              SystemCallFilter = ["@system-service" "~@privileged @resources @network-io"];
              SystemCallErrorNumber = "EPERM";
              UMask = "0077";
              LimitAS = workerAddressSpaceMiB * 1024 * 1024;
              # As WORKER_CPU_SECONDS and WORKER_WALL_SECONDS in crates/donation-history.
              LimitCPU = 60;
              LimitNOFILE = 64;
              LimitCORE = 0;
              LimitFSIZE = 157286400;
              TasksMax = 4;
              MemoryMax = "${toString (workerAddressSpaceMiB + 640)}M";
              MemorySwapMax = 0;
              RuntimeMaxSec = 90;
              TimeoutStopSec = 1;
            };
          };
        })

        (lib.mkIf store.enable {
          users.users.ankiquest-donation-store = {
            isSystemUser = true;
            group = "ankiquest-donation";
          };
          systemd.services.ankiquest-donation-store = {
            description = "AnkiQuest donation store";
            wantedBy = ["multi-user.target"];
            requires = ["ankiquest-donation.socket"];
            after = ["ankiquest-donation.socket"];
            unitConfig.RequiresMountsFor = [store.stateDir];
            environment.ANKIQUEST_DONATION_SOCKET = donationSocket;
            serviceConfig = {
              ExecStart = "${lib.getExe store.package} donation-store ${store.stateDir} ${store.socket} ${toString store.storageLimitBytes}";
              User = "ankiquest-donation-store";
              Group = "ankiquest-donation";
              RuntimeDirectory = baseNameOf (dirOf store.socket);
              RuntimeDirectoryMode = "0750";
              ReadWritePaths = [store.stateDir];
              Restart = "always";
              RestartSec = 5;
              # Members of the group, such as the tunnel to the server, may connect.
              UMask = "0007";
              PrivateNetwork = true;
              RestrictAddressFamilies = ["AF_UNIX"];
              ProtectHome = true;
              ProtectSystem = "strict";
              PrivateTmp = true;
              PrivateDevices = true;
              ProtectKernelTunables = true;
              ProtectKernelModules = true;
              ProtectControlGroups = true;
              CapabilityBoundingSet = "";
              NoNewPrivileges = true;
              RestrictNamespaces = true;
              LockPersonality = true;
              MemoryDenyWriteExecute = true;
              SystemCallArchitectures = "native";
              SystemCallFilter = ["@system-service" "~@privileged @resources"];
            };
          };
          systemd.tmpfiles.rules = ["d ${store.stateDir} 0700 ankiquest-donation-store ankiquest-donation -"];
        })

        (lib.mkIf cfg.enable {
          assertions = [
            {
              assertion = !cfg.privateSite || cfg.sitePasswordFile != null || withToken != {} || cfg.registration;
              message = "services.ankiquest.privateSite needs sitePasswordFile, a user tokenFile, or registration.";
            }
            {
              assertion = withToken == {} || cfg.configuredTokens == "enabled";
              message = "services.ankiquest.users.<name>.tokenFile is set for ${lib.concatStringsSep ", " (lib.attrNames withToken)}, but configuredTokens is \"disabled\". Set services.ankiquest.configuredTokens = \"enabled\" to keep these sign-ins, or remove the tokenFile entries.";
            }
            {
              assertion = withOAuth == {} || cfg.domain != null;
              message = "services.ankiquest.oauth needs domain for its callback addresses.";
            }
          ];
          # systemd holds the port and passes it in. Connections nginx makes to
          # it belong to the socket unit, so the service's own address rules can
          # shut it out of loopback and the private network entirely.
          systemd.sockets.ankiquest = {
            description = "ankiquest socket";
            wantedBy = ["sockets.target"];
            listenStreams = ["127.0.0.1:${toString cfg.port}"];
          };

          systemd.services.ankiquest = {
            description = "ankiquest";
            wantedBy = ["multi-user.target"];
            requires = ["ankiquest.socket"] ++ donationUnits;
            after = ["network.target" "anki-sync-server.service" "ankiquest.socket"] ++ donationUnits;
            environment.ANKIQUEST_CONFIG = configFile;
            environment.ANKIQUEST_DONATION_SOCKET = lib.mkIf serverMerges donationSocket;
            serviceConfig = {
              ExecStart = lib.getExe cfg.package;
              SupplementaryGroups = lib.optional cfg.donations "ankiquest-donation";
              DynamicUser = true;
              StateDirectory = "ankiquest";
              BindReadOnlyPaths = lib.optional (cfg.syncBase != null) "${cfg.syncBase}:${syncMount}";
              LoadCredential =
                lib.mapAttrsToList (name: u: "token-${name}:${toString u.tokenFile}") withToken
                ++ lib.optional (cfg.sitePasswordFile != null) "site-password:${toString cfg.sitePasswordFile}"
                ++ lib.mapAttrsToList (name: c: "oauth-${name}:${toString c.clientSecretFile}") withOAuth
                ++ lib.optional (cfg.reportEmail != null) "report-email-token:${toString cfg.reportEmail.tokenFile}";
              Restart = "always";
              RestartSec = 5;

              # It only ever connects out to the ntfy server, sign-in providers and Cloudflare's API, over the internet.
              IPAddressDeny = [
                "localhost"
                "link-local"
                "multicast"
                "0.0.0.0/8"
                "10.0.0.0/8"
                "100.64.0.0/10"
                "172.16.0.0/12"
                "192.168.0.0/16"
                "fc00::/7"
              ];
              # AF_UNIX for name lookups through nscd.
              RestrictAddressFamilies = ["AF_UNIX" "AF_INET" "AF_INET6"];
              # Only its own state directory under /var/lib; the rest is hidden.
              TemporaryFileSystem = "/var/lib:ro";
              InaccessiblePaths = ["-/mnt" "-/media" "-/srv"];
              ProtectHome = true;
              ProtectSystem = "strict";
              PrivateTmp = true;
              PrivateDevices = true;
              DevicePolicy = "closed";
              PrivateUsers = true;
              PrivateIPC = true;
              ProtectProc = "invisible";
              ProcSubset = "pid";
              ProtectClock = true;
              ProtectHostname = true;
              ProtectKernelLogs = true;
              ProtectKernelModules = true;
              ProtectKernelTunables = true;
              ProtectControlGroups = true;
              CapabilityBoundingSet = "";
              NoNewPrivileges = true;
              RestrictNamespaces = true;
              RestrictRealtime = true;
              RestrictSUIDSGID = true;
              LockPersonality = true;
              MemoryDenyWriteExecute = true;
              RemoveIPC = true;
              SystemCallArchitectures = "native";
              SystemCallFilter = ["@system-service" "~@privileged @resources"];
              SystemCallErrorNumber = "EPERM";
              UMask = "0077";
            };
          };

          environment.systemPackages = [
            # The state belongs to the service's dynamic user, so run as it. Commands that
            # change players back the database up first. The dynamic user writes those
            # snapshots to a runtime directory of its own, and root moves them to
            # /var/backups/ankiquest afterwards: where systemd id-maps the state
            # directory, its owner on the host isn't that user, so handing the user
            # the backup directory by that owner doesn't work.
            (pkgs.writeShellScriptBin "ankiquest-admin" ''
              set -e
              backups=/var/backups/ankiquest
              name=ankiquest-admin-$$
              spool=/run/$name
              private=/run/private/$name
              # A failed handoff can leave files for recovery. Never reuse that directory.
              if [ -e "$spool" ] || [ -L "$spool" ] || [ -e "$private" ]; then
                echo "Backup staging directory already exists: $spool" >&2
                exit 1
              fi
              ${pkgs.coreutils}/bin/install -d -m 0700 "$backups"
              status=0
              ${config.systemd.package}/bin/systemd-run --quiet --pipe --wait --collect \
                -p User=ankiquest -p DynamicUser=yes -p StateDirectory=ankiquest \
                -p RuntimeDirectory="$name" -p RuntimeDirectoryMode=0700 -p RuntimeDirectoryPreserve=yes \
                -E ANKIQUEST_BACKUP_DIR="$spool" \
                ${lib.getExe cfg.package} ${configFile} admin "$@" \
                > >(${pkgs.gnused}/bin/sed -u "s|$spool/|$backups/|g") \
                2> >(${pkgs.gnused}/bin/sed -u "s|$spool/|$backups/|g" >&2) || status=$?
              # With DynamicUser and RuntimeDirectoryPreserve, systemd exposes
              # the private directory through a symlink. Walk the directory itself.
              if [ -L "$spool" ]; then
                [ "$spool" -ef "$private" ] || exit 1
              fi
              sourceDir=$spool
              if [ -d "$private" ]; then
                sourceDir=$private
              fi
              if [ -d "$sourceDir" ]; then
                # A failed VACUUM INTO can leave an incomplete file. A failed
                # player change can still have a completed pre-change backup.
                if [ "$status" -eq 0 ] || [ "$1" != backup ]; then
                  ${pkgs.findutils}/bin/find "$sourceDir" -mindepth 1 -maxdepth 1 -type f -size +0c -name 'ankiquest-*.db' \
                    -exec ${pkgs.coreutils}/bin/mv -n -t "$backups" {} +
                  ${pkgs.coreutils}/bin/chown -R root:root "$backups"
                fi
                # A collision leaves the new snapshot here. Fail instead of deleting it.
                ${pkgs.coreutils}/bin/rmdir "$sourceDir"
                if [ -L "$spool" ]; then
                  ${pkgs.coreutils}/bin/unlink "$spool"
                fi
              elif [ "$status" -eq 0 ]; then
                echo "Missing backup staging directory: $spool" >&2
                exit 1
              fi
              wait
              exit "$status"
            '')
          ];

          services.nginx.virtualHosts = lib.mkIf (cfg.domain != null) {
            ${cfg.domain} = {
              forceSSL = true;
              enableACME = true;
              locations."/" = {
                proxyPass = "http://127.0.0.1:${toString cfg.port}";
                extraConfig = ''
                  client_max_body_size 26m;
                  proxy_set_header X-AnkiQuest-Client-IP $remote_addr;
                '';
              };
              # A donation may be 150 MB.
              locations."/api/donations/" = lib.mkIf cfg.donations {
                proxyPass = "http://127.0.0.1:${toString cfg.port}";
                extraConfig = ''
                  client_max_body_size 150m;
                  # The answer comes after the worker merged the upload, which may
                  # take up to its 90-second limit.
                  proxy_read_timeout 150s;
                  proxy_set_header X-AnkiQuest-Client-IP $remote_addr;
                '';
              };
              # The path names the collection, so keep it apart from the address. Retracting
              # needs this location also while new donations without an account are off.
              locations."/api/accountless-donations/" = lib.mkIf cfg.donations {
                proxyPass = "http://127.0.0.1:${toString cfg.port}";
                extraConfig = ''
                  access_log off;
                  client_max_body_size 50m;
                  proxy_set_header X-AnkiQuest-Client-IP $remote_addr;
                '';
              };
            };
          };
        })
      ];
    };
  };
}
