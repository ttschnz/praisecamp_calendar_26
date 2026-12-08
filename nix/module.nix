{
  config,
  lib,
  pkgs,
  ...
}:

# NixOS module for the PraiseCamp calendar feed.
#
#   services.praisecamp-ics.enable = true;
#
# gives praisecamp-ics.service, serving http://<listenAddress>:<port>/calendar.ics (and /pc_calendar.ics,
# the path of the 2024 version) plus a status page on /. The site is only fetched when the calendar is
# requested and the cached copy is older than cacheTtl. The last good calendar is kept in
# /var/lib/praisecamp-ics, so it is still served after a restart while the site is down.

let
  cfg = config.services.praisecamp-ics;
  inherit (lib)
    hasInfix
    mkEnableOption
    mkIf
    mkOption
    optionalAttrs
    types
    ;

  stateDir = "/var/lib/praisecamp-ics";
  bind =
    if hasInfix ":" cfg.listenAddress then
      "[${cfg.listenAddress}]:${toString cfg.port}"
    else
      "${cfg.listenAddress}:${toString cfg.port}";
  privilegedPort = cfg.port < 1024;
in
{
  options.services.praisecamp-ics = {
    enable = mkEnableOption "the PraiseCamp programme, seminars and workshops as an iCalendar feed";

    package = mkOption {
      type = types.package;
      default = pkgs.callPackage ./package.nix { };
      defaultText = lib.literalExpression "pkgs.callPackage ./package.nix { }";
      description = "Package with the praisecamp-ics binary.";
    };

    listenAddress = mkOption {
      type = types.str;
      default = "127.0.0.1";
      example = "0.0.0.0";
      description = ''
        Address to listen on. Keep the loopback address behind a reverse proxy on the same host;
        use 0.0.0.0 or :: (and openFirewall) to let calendar apps on other machines subscribe directly.
      '';
    };

    port = mkOption {
      type = types.port;
      default = 1234;
      description = "TCP port of the feed.";
    };

    openFirewall = mkOption {
      type = types.bool;
      default = false;
      description = "Open the port in the firewall.";
    };

    siteUrl = mkOption {
      type = types.str;
      default = "https://app.praisecamp.ch";
      description = "The WordPress site behind the PraiseCamp app.";
    };

    cacheTtl = mkOption {
      type = types.ints.positive;
      default = 900;
      description = "Seconds a fetched calendar is served before a request triggers a refetch.";
    };

    retryAfter = mkOption {
      type = types.ints.positive;
      default = 120;
      description = "Seconds to wait after a failed fetch before trying again (the cached calendar is served meanwhile).";
    };

    maxWait = mkOption {
      type = types.ints.unsigned;
      default = 10;
      description = "Seconds a request waits for a refetch before it gets the cached calendar instead.";
    };

    defaultDuration = mkOption {
      type = types.ints.unsigned;
      default = 60;
      description = ''
        Minutes given to programme items that only have a start ("ab 14:00") or only an end ("bis 00:15").
        0 makes them points in time.
      '';
    };

    campYear = mkOption {
      type = types.nullOr types.ints.positive;
      default = null;
      example = 2026;
      description = ''
        Year of the camp's December days. null reads it from the site's front page
        ("27.12.2026 – 01.01.2027"); set it if the front page stops showing the dates.
      '';
    };

    calendarName = mkOption {
      type = types.str;
      default = "PraiseCamp";
      description = "Calendar name shown in calendar apps.";
    };

    logLevel = mkOption {
      type = types.str;
      default = "info";
      example = "info,praisecamp_ics=debug";
      description = "RUST_LOG filter for the journal.";
    };
  };

  config = mkIf cfg.enable {
    systemd.services.praisecamp-ics = {
      description = "PraiseCamp calendar feed on ${bind}";
      documentation = [ "https://github.com/ttschnz/praisecamp_calendar_26" ];
      wantedBy = [ "multi-user.target" ];
      wants = [ "network-online.target" ];
      after = [ "network-online.target" ];

      environment = {
        LISTEN_ADDR = bind;
        SITE_URL = cfg.siteUrl;
        CACHE_TTL_SECS = toString cfg.cacheTtl;
        RETRY_AFTER_SECS = toString cfg.retryAfter;
        MAX_WAIT_SECS = toString cfg.maxWait;
        DEFAULT_DURATION_MIN = toString cfg.defaultDuration;
        CALENDAR_NAME = cfg.calendarName;
        CACHE_FILE = "${stateDir}/calendar.ics";
        RUST_LOG = cfg.logLevel;
      }
      // optionalAttrs (cfg.campYear != null) { CAMP_YEAR = toString cfg.campYear; };

      serviceConfig = {
        ExecStart = lib.getExe cfg.package;
        Restart = "on-failure";
        RestartSec = 5;

        DynamicUser = true;
        StateDirectory = "praisecamp-ics";
        StateDirectoryMode = "0700";
        WorkingDirectory = stateDir;
        UMask = "0077";

        # Only a port below 1024 needs a capability (and then no private user namespace).
        CapabilityBoundingSet = if privilegedPort then "CAP_NET_BIND_SERVICE" else "";
        AmbientCapabilities = if privilegedPort then "CAP_NET_BIND_SERVICE" else "";
        PrivateUsers = !privilegedPort;

        NoNewPrivileges = true;
        PrivateTmp = true;
        PrivateDevices = true;
        PrivateIPC = true;
        RemoveIPC = true;
        ProtectSystem = "strict";
        ProtectHome = true;
        ProtectKernelTunables = true;
        ProtectKernelModules = true;
        ProtectKernelLogs = true;
        ProtectControlGroups = true;
        ProtectClock = true;
        ProtectHostname = true;
        ProtectProc = "invisible";
        ProcSubset = "pid";
        RestrictSUIDSGID = true;
        RestrictNamespaces = true;
        RestrictRealtime = true;
        RestrictAddressFamilies = [
          "AF_UNIX"
          "AF_INET"
          "AF_INET6"
        ];
        LockPersonality = true;
        MemoryDenyWriteExecute = true;
        SystemCallArchitectures = "native";
        SystemCallFilter = [
          "@system-service"
          "~@privileged"
          "~@resources"
        ];
        SystemCallErrorNumber = "EPERM";
        MemoryMax = "256M";
        TasksMax = 64;
      };
    };

    networking.firewall.allowedTCPPorts = mkIf cfg.openFirewall [ cfg.port ];
  };
}
