# NixOS VM test: the module's hardened service fetches a fake copy of the site (nix/test-site, served by
# python's http.server), serves the calendar, and keeps serving it after a restart while the site is down.
{ module }:
{
  name = "praisecamp-ics";

  nodes.machine =
    { pkgs, ... }:
    {
      imports = [ module ];

      systemd.services.fake-site = {
        wantedBy = [ "multi-user.target" ];
        before = [ "praisecamp-ics.service" ];
        serviceConfig = {
          ExecStart = "${pkgs.python3}/bin/python3 -m http.server 8080 --bind 127.0.0.1 --directory ${./test-site}";
          DynamicUser = true;
        };
      };

      services.praisecamp-ics = {
        enable = true;
        siteUrl = "http://127.0.0.1:8080";
        # every request refetches, so the restart below exercises the fallback to the cache file
        cacheTtl = 1;
        maxWait = 2;
        logLevel = "debug";
      };

      environment.systemPackages = [ pkgs.curl ];
    };

  testScript = ''
    from datetime import timedelta

    machine.wait_for_unit("fake-site.service")
    machine.wait_for_open_port(8080)
    machine.wait_for_unit("praisecamp-ics.service")
    machine.wait_for_open_port(1234)

    ics = machine.succeed("curl -sf http://127.0.0.1:1234/calendar.ics")
    for expected in [
        "X-WR-CALNAME:PraiseCamp",
        "BEGIN:VTIMEZONE",
        "TZID:Europe/Zurich",
        "SUMMARY:Seminar: HOW TO FRIEND",
        "LOCATION:Halle 2 | 2. OG | Bereich D",
        "DTSTART;TZID=Europe/Zurich:20261228T140000",  # Zurich time as on the site, not UTC
        "SUMMARY:Staff Celebration",
        "LOCATION:Halle 1 | EG | Galerie Nord",  # from the linked page
        "SUMMARY:Plenum",  # linked page is a 404: kept without details
    ]:
        assert expected in ics, f"{expected!r} missing from:\n{ics}"
    assert "SUMMARY:Seminare" not in ics, "placeholder tile for a slot with seminars should be dropped"
    assert ics.count("BEGIN:VEVENT") == 3, ics
    machine.succeed("curl -sf http://127.0.0.1:1234/pc_calendar.ics | grep -q 'SUMMARY:Plenum'")
    machine.succeed("curl -sf http://127.0.0.1:1234/ | grep -q '3 events'")

    with subtest("site down: the cached calendar is served, also after a restart"):
        machine.succeed("systemctl stop fake-site.service")
        machine.succeed("systemctl restart praisecamp-ics.service")
        machine.wait_for_open_port(1234)
        headers = machine.succeed("curl -sf -D - -o /tmp/stale.ics http://127.0.0.1:1234/calendar.ics")
        assert "x-cache: stale" in headers.lower(), headers
        machine.succeed("grep -q 'SUMMARY:Seminar: HOW TO FRIEND' /tmp/stale.ics")
        # the response came after maxWait; the refetch keeps retrying (2 s, 6 s) before it records the error
        machine.wait_until_succeeds("curl -sf http://127.0.0.1:1234/ | grep -q 'last error'", timeout=timedelta(seconds=30))
  '';
}
