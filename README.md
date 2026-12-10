# praisecamp-ics

Serves the PraiseCamp app's programme, seminars and workshops as an iCalendar feed,
so you can subscribe to `http://<host>:1234/calendar.ics` instead of using the app.

The Android app (`appapppraisecampch.wpapp`) is a WPMobile.App WebView around the
WordPress site <https://app.praisecamp.ch/>. This service reads that site:

| Source | What it gives |
| --- | --- |
| Pages titled `27.12.` … `01.01.` (REST API) | Daily programme tiles: "Frühstück 7:15 bis 8:30", "Seminare ab 14:00", … |
| Pages the tiles link to (`/plenum/`, `/staff-celebration/`, …) | Location and description of programme items. Most are published only shortly before the camp; until then (404) the items have no details |
| `workshop-seminar` posts (REST API) + each post's page | Seminars and workshops (one post, and one event, per seminar/workshop and slot) with date, start/end, room, speaker, language, description |
| Front page ("27.12.2026 – 01.01.2027") | The year for dates written as "28.12." |

## Run

### NixOS

The flake provides `nixosModules.default`. Without flakes, import `nix/module.nix` from a pinned tarball:

```nix
{ ... }:
let
  rev = "<commit>";
  src = builtins.fetchTarball {
    url = "https://github.com/ttschnz/praisecamp_calendar_26/archive/${rev}.tar.gz";
    sha256 = "<nix-prefetch-url --unpack of that url>";
  };
  port = 1234;
in
{
  imports = [ "${src}/nix/module.nix" ];

  services.praisecamp-ics = {
    enable = true;
    listenAddress = "0.0.0.0";
    inherit port;
    openFirewall = true;
    # cacheTtl = 900;        # seconds before a request triggers a refetch
    # defaultDuration = 60;  # minutes for items with only a start or only an end
  };
}
```

The service runs as a dynamic user with a read-only system; the last good calendar is kept in
`/var/lib/praisecamp-ics/calendar.ics`. Logs: `journalctl -u praisecamp-ics`.

`nix flake check` builds the package (with the unit tests) and boots a NixOS VM that runs the module
against a fake copy of the site (`nix/test-site`), including a workshop page that stops loading and the
fallback to the cached calendar.

### Docker / Cargo

```sh
docker compose up -d --build
# or with a Rust toolchain (nix develop gives one):
cargo run --release
```

Then subscribe to `http://<host>:1234/calendar.ics`. `/pc_calendar.ics` (the path of
the 2024 version) serves the same feed. `http://<host>:1234/` shows the cache state and
the last error.

## Caching

* A successful fetch is cached for `CACHE_TTL_SECS`.
* After that, a request triggers a refetch. If the refetch fails, or takes longer than
  `MAX_WAIT_SECS`, the last good calendar is served with `X-Cache: stale`. A slow refetch
  keeps running in the background.
* After a failed fetch there is no new attempt for `RETRY_AFTER_SECS`.
* Each HTTP request to the site is tried 3 times, because its server behind Cloudflare
  now and then answers 520/522.
* Every refresh loads each seminar/workshop page (well over 100). One that still fails keeps
  its event from the previous refresh, or is left out until it loads if there is none (right
  after a restart). `/` lists these pages under `warnings`. Only if none of them loads does
  the refresh fail.
* With `CACHE_FILE` set (the Docker image uses `/data/calendar.ics`), the last good
  calendar survives restarts.
* With nothing cached and the site down, `/calendar.ics` returns 503.

## Configuration (environment variables)

| Variable | Default | Meaning |
| --- | --- | --- |
| `LISTEN_ADDR` | `0.0.0.0:1234` | Address to listen on |
| `SITE_URL` | `https://app.praisecamp.ch` | WordPress site to read |
| `CACHE_TTL_SECS` | `900` | How long a fetched calendar is served before refetching |
| `RETRY_AFTER_SECS` | `120` | Pause after a failed fetch |
| `MAX_WAIT_SECS` | `10` | Longest a request waits for a refetch when a cached calendar exists |
| `DEFAULT_DURATION_MIN` | `60` | Length of items with only a start ("ab 14:00") or only an end ("bis 00:15") |
| `CACHE_FILE` | unset | File the last good calendar is written to and loaded from at startup |
| `CAMP_YEAR` | from the site | Year of the December days, if the front page stops showing it |
| `CALENDAR_NAME` | `PraiseCamp` | Calendar name shown in calendar apps |
| `RUST_LOG` | `info` | Log level, e.g. `info,praisecamp_ics=debug` |

## Notes

* Times are written as on the site, in Europe/Zurich local time (`DTSTART;TZID=Europe/Zurich:…`,
  with the time zone's definition in the feed), so calendar apps show them in Zurich time.
* Times before 05:00 count as the night after the listed day ("Ü18 Lounge bis 00:15").
* Items that give only a start or only an end get `DEFAULT_DURATION_MIN`. The description
  then shows the original text ("Zeit laut App: ab 14:00") and says the end or start is not given.
* Programme tiles that the individual entries replace are left out: a tile linking to a
  seminar/workshop post (e.g. "Outreach", once published), and the bare "Seminare" /
  "Workshops" tiles for slots that have individual seminars/workshops. Tiles that say more
  ("Workshops & Speeddating") stay.
* A linked page that fails to load (other than 404) only costs that item its details; the
  refresh still succeeds. For seminar/workshop pages see Caching. A failure of the REST API
  fails the refresh, and the cached calendar is served.
* Event UIDs are stable (`workshop-<post id>`, `programm-<date>-<title>`), so calendar apps
  update events in place when times change.
* The parsing depends on the Elementor markup (`.elementor-cta` tiles, icon lists on the
  workshop pages). If the site is rebuilt, the fetch fails rather than returning an empty
  calendar, and the cached calendar keeps being served. `/` shows the error.
