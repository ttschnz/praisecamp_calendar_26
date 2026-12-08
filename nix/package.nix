{
  lib,
  rustPlatform,
}:

# The calendar service: a single binary, configured through environment variables (see README.md).
#
#   bin/praisecamp-ics   serves /calendar.ics (and /pc_calendar.ics) on LISTEN_ADDR (default 0.0.0.0:1234)

let
  fs = lib.fileset;
  manifest = (lib.importTOML ../Cargo.toml).package;
in
rustPlatform.buildRustPackage {
  pname = manifest.name;
  inherit (manifest) version;

  src = fs.toSource {
    root = ../.;
    fileset = fs.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../src
    ];
  };

  # all dependencies come from crates.io, so the lock file is enough (no vendor hash to maintain)
  cargoLock.lockFile = ../Cargo.lock;

  # the unit tests parse HTML snippets and need no network
  doCheck = true;

  meta = {
    inherit (manifest) description;
    homepage = "https://github.com/ttschnz/praisecamp_calendar_26";
    mainProgram = "praisecamp-ics";
    platforms = lib.platforms.unix;
  };
}
