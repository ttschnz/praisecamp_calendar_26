# NixOS VM test: the module's hardened service fetches a fake copy of the site (nix/test-site, served by
# python's http.server), serves the calendar, keeps a seminar/workshop whose page stops loading, and keeps
# serving the calendar after a restart while the site is down.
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
          DynamicUser = true;
          # a writable copy, so the test can break single pages (with DynamicUser the state
          # directory is a symlink, hence copying the contents into "…/fake-site/")
          StateDirectory = "fake-site";
          ExecStartPre = "${pkgs.coreutils}/bin/cp -r --no-preserve=mode ${./test-site}/. /var/lib/fake-site/";
          ExecStart = "${pkgs.python3}/bin/python3 -m http.server 8080 --bind 127.0.0.1 --directory /var/lib/fake-site";
        };
      };

      services.praisecamp-ics = {
        enable = true;
        siteUrl = "http://127.0.0.1:8080";
        # every request refetches, so the steps below exercise the fallbacks (the pause between
        # fetch attempts must be short too, or there is no refetch for 120 s)
        cacheTtl = 1;
        retryAfter = 1;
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
        # same slot as HOW TO FRIEND: its own event
        "SUMMARY:Workshop: Gottes Stimme hören",
        "LOCATION:Halle 3 | EG | Raum 4",
        "DTSTART;TZID=Europe/Zurich:20261228T140000",  # Zurich time as on the site, not UTC
        "SUMMARY:Staff Celebration",
        "LOCATION:Halle 1 | EG | Galerie Nord",  # from the linked page
        "SUMMARY:Plenum",  # linked page is a 404: kept without details
    ]:
        assert expected in ics, f"{expected!r} missing from:\n{ics}"
    assert ics.count("DTSTART;TZID=Europe/Zurich:20261228T140000") == 2, ics
    assert "SUMMARY:Seminare" not in ics, "placeholder tile for a slot with seminars should be dropped"
    assert ics.count("BEGIN:VEVENT") == 4, ics
    machine.succeed("curl -sf http://127.0.0.1:1234/pc_calendar.ics | grep -q 'SUMMARY:Plenum'")
    machine.succeed("curl -sf http://127.0.0.1:1234/ | grep -q '4 events'")

    with subtest("a seminar/workshop page that stops loading keeps its previous version"):
        machine.succeed("rm -r /var/lib/fake-site/workshop-seminar/gottes-stimme-hoeren")
        # only a calendar request triggers a refetch; the status page just reports
        machine.wait_until_succeeds(
            "curl -sf -o /dev/null http://127.0.0.1:1234/calendar.ics"
            " && curl -sf http://127.0.0.1:1234/ | grep -q 'kept the previous version'",
            timeout=timedelta(seconds=30),
        )
        status = machine.succeed("curl -sf http://127.0.0.1:1234/")
        assert "4 events" in status and "last error" not in status, status
        machine.succeed("curl -sf http://127.0.0.1:1234/calendar.ics | grep -q 'SUMMARY:Workshop: Gottes Stimme hören'")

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
