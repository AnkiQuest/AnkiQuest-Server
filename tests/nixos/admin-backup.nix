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
  '';
}
