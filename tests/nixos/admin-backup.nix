# `ankiquest-admin backup` leaves a readable snapshot, owned by root, in
# /var/backups/ankiquest. On systemd 262 the service's state directory is
# id-mapped, so the dynamic user that writes the snapshot doesn't own it on
# the host.
{
  pkgs,
  self,
}:
pkgs.testers.runNixOSTest {
  name = "ankiquest-admin-backup";

  nodes.machine = {
    imports = [self.nixosModules.default];
    services.ankiquest.enable = true;
    # Exercise a failed backup after SQLite has created a file, and a
    # successful one whose filename already exists outside the service.
    services.ankiquest.package = pkgs.writeShellScriptBin "ankiquest" ''
      if [ "$2" = admin ] && [ "$3" = backup ] && [ -e /run/mock-backup ]; then
        if [ -e /run/complete-backup ]; then
          printf 'new' > "$ANKIQUEST_BACKUP_DIR/ankiquest-test-manual.db"
          exit 0
        fi
        printf 'partial' > "$ANKIQUEST_BACKUP_DIR/ankiquest-failed-manual.db"
        exit 1
      fi
      exec ${pkgs.lib.getExe self.packages.x86_64-linux.default} "$@"
    '';
    environment.systemPackages = [pkgs.curl pkgs.sqlite];
  };

  testScript = ''
    machine.wait_for_unit("ankiquest.socket")
    machine.wait_until_succeeds("curl -sf http://127.0.0.1:8097/api/health")

    out = machine.succeed("ankiquest-admin backup")
    snapshot = out.strip().split(" to ")[-1]
    assert snapshot.startswith("/var/backups/ankiquest/"), out

    machine.succeed(f"test -s {snapshot}")
    machine.succeed(f"test \"$(stat -c %U {snapshot})\" = root")
    machine.succeed(f"sqlite3 -readonly {snapshot} 'pragma integrity_check' | grep -qx ok")
    machine.fail("ls -d /run/ankiquest-admin-*")
    machine.fail("ls -d /run/private/ankiquest-admin-*")

    target = "/var/backups/ankiquest/ankiquest-test-manual.db"
    machine.succeed("touch /run/mock-backup")
    machine.fail("ankiquest-admin backup")
    machine.succeed("test ! -e /var/backups/ankiquest/ankiquest-failed-manual.db")
    machine.succeed("grep -qx partial /run/ankiquest-admin-*/ankiquest-failed-manual.db")

    machine.succeed(f"printf old > {target} && touch /run/complete-backup")
    machine.fail("ankiquest-admin backup")
    machine.succeed(f"test \"$(cat {target})\" = old")
    machine.succeed("grep -qx new /run/ankiquest-admin-*/ankiquest-test-manual.db")
  '';
}
