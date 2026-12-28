# A server keeps donated files on a donation store on another machine, reached
# through an SSH tunnel that the store's machine opens: an upload goes through
# the tunnel to the store's worker, a stopped tunnel makes uploads wait, and a
# retraction reaches the store once the tunnel is back.
{
  pkgs,
  self,
}: let
  tunnelUser = "ankiquest-store-tunnel";
  # Where the tunnel puts the store's socket on the server.
  serverSocket = "/run/ankiquest-store/store.sock";
  collection = "d4519c4e-8c1a-4d3b-9f2e-1a2b3c4d5e6f";
in
  pkgs.testers.runNixOSTest {
    name = "ankiquest-donation-store";

    nodes = {
      server = {
        imports = [self.nixosModules.default];
        services.ankiquest = {
          enable = true;
          donations = true;
          donationStore = serverSocket;
          # Cerro signs up for an account, as players do.
          registration = true;
        };
        environment.systemPackages = [pkgs.curl pkgs.sqlite];

        # The tunnel may only bind the store's socket, readable by the server's group.
        users.users.${tunnelUser} = {
          isSystemUser = true;
          group = "ankiquest-donation";
          home = "/var/lib/${tunnelUser}";
          createHome = true;
          shell = pkgs.bashInteractive;
        };
        systemd.tmpfiles.rules = ["d ${dirOf serverSocket} 0750 ${tunnelUser} ankiquest-donation -"];
        services.openssh = {
          enable = true;
          extraConfig = ''
            # Remote forwarding of the socket only: sshd checks remote socket
            # forwards against AllowTcpForwarding too, and PermitListen none
            # refuses every TCP port. Commands do nothing.
            Match User ${tunnelUser}
              AllowTcpForwarding remote
              PermitListen none
              AllowStreamLocalForwarding remote
              ForceCommand ${pkgs.coreutils}/bin/false
              StreamLocalBindMask 0117
              StreamLocalBindUnlink yes
              PermitTTY no
              X11Forwarding no
          '';
        };
      };

      home = {
        imports = [self.nixosModules.default];
        services.ankiquest-donation-store.enable = true;
        environment.systemPackages = [pkgs.curl];
      };
    };

    testScript = ''
      import json

      token = None

      def api(method, path, data=None, headers=()):
          args = [f"-H 'authorization: Bearer {token}'", f"-X {method}"]
          args += [f"-H '{h}'" for h in headers]
          if data is not None:
              args.append(f"--data-binary '{data}'")
          out = server.succeed(
              f"curl -s -o /tmp/body -w '%{{http_code}}' {' '.join(args)} "
              f"http://127.0.0.1:8097{path}"
          )
          return int(out), server.succeed("cat /tmp/body")

      def queued():
          return server.succeed(
              "sqlite3 -readonly /var/lib/private/ankiquest/ankiquest.db "
              "'select count(*) from donation_store_deletions'"
          ).strip()

      tunnel = (
          "systemd-run --unit tunnel ${pkgs.openssh}/bin/ssh -i /root/tunnel -N "
          "-o StrictHostKeyChecking=no -o ExitOnForwardFailure=yes "
          "-o ServerAliveInterval=5 "
          "-R ${serverSocket}:/run/ankiquest-donation-store/store.sock "
          "${tunnelUser}@server"
      )

      start_all()
      server.wait_for_unit("ankiquest.socket")
      server.wait_for_unit("sshd.service")
      home.wait_for_unit("ankiquest-donation-store.service")
      home.wait_for_file("/run/ankiquest-donation-store/store.sock")
      created = server.succeed(
          "curl -sf -X POST -H 'content-type: application/json' "
          "--data '{\"user\":\"cerro\",\"password\":\"a long enough password\"}' "
          "http://127.0.0.1:8097/api/accounts"
      )
      token = json.loads(created)["token"]

      with subtest("the store's machine opens the tunnel with a key that may only forward"):
          home.succeed("ssh-keygen -q -t ed25519 -N ''' -f /root/tunnel")
          key = home.succeed("cat /root/tunnel.pub").strip()
          server.succeed(
              "install -d -m 0700 -o ${tunnelUser} /var/lib/${tunnelUser}/.ssh",
              f"echo 'restrict,port-forwarding {key}' > /var/lib/${tunnelUser}/.ssh/authorized_keys",
              "chown ${tunnelUser} /var/lib/${tunnelUser}/.ssh/authorized_keys",
          )
          home.succeed(tunnel)
          try:
              server.wait_for_file("${serverSocket}", timeout=120)
          except Exception:
              print(home.execute("journalctl -u tunnel --no-pager")[1])
              raise
          home.fail("${pkgs.openssh}/bin/ssh -i /root/tunnel -o StrictHostKeyChecking=no ${tunnelUser}@server true")
          home.fail(
              "timeout 20 ${pkgs.openssh}/bin/ssh -i /root/tunnel -o StrictHostKeyChecking=no "
              "-o ExitOnForwardFailure=yes -N -R 127.0.0.1:2398:127.0.0.1:22 ${tunnelUser}@server"
          )

      with subtest("an upload goes through the tunnel to the store's worker"):
          status, body = api("PUT", "/api/donations/cerro/${collection}/enrollment", '{"disclosure":1}')
          assert status == 200, body
          status, body = api(
              "PUT", "/api/donations/cerro/${collection}", "not an anki export",
              ["x-ankiquest-disclosure: 1", "x-ankiquest-reviews: 1"],
          )
          # The store's worker refused the export: the request got there and back.
          assert status == 400, (status, body)
          assert "export" in json.loads(body)["error"].lower(), body

      with subtest("while the tunnel is down, uploads wait"):
          home.succeed("systemctl stop tunnel")
          server.wait_until_succeeds("! curl -s --unix-socket ${serverSocket} http://store/collections")
          headers = server.succeed(
              f"curl -s -D - -o /dev/null -X PUT -H 'authorization: Bearer {token}' "
              "-H 'x-ankiquest-disclosure: 1' -H 'x-ankiquest-reviews: 1' "
              "--data-binary x http://127.0.0.1:8097/api/donations/cerro/${collection}"
          ).lower()
          assert " 503" in headers.splitlines()[0], headers
          assert "retry-after: 3600" in headers, headers

      with subtest("a retraction reaches the store once the tunnel is back"):
          status, body = api("PUT", "/api/donations/cerro/${collection}/retraction/server")
          assert status == 200, body
          assert queued() == "1"
          home.succeed("systemctl reset-failed tunnel || true", tunnel)
          server.wait_for_file("${serverSocket}")
          server.wait_until_succeeds("test \"$(sqlite3 -readonly /var/lib/private/ankiquest/ankiquest.db 'select count(*) from donation_store_deletions')\" = 0", timeout=180)

      with subtest("the store keeps working after a restart"):
          home.succeed("systemctl restart ankiquest-donation-store")
          home.wait_for_file("/run/ankiquest-donation-store/store.sock")
          home.succeed("curl -sf --unix-socket /run/ankiquest-donation-store/store.sock http://store/collections | grep -qx '\\[\\]'")
    '';
  }
