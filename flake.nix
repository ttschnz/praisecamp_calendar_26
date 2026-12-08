{
  description = "The PraiseCamp app's programme, seminars and workshops as an iCalendar feed";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      inherit (nixpkgs) lib;
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];
      forAllSystems = f: lib.genAttrs systems (system: f system nixpkgs.legacyPackages.${system});
    in
    {
      # nix build / nix run github:ttschnz/praisecamp_calendar_26
      packages = forAllSystems (
        system: pkgs: rec {
          praisecamp-ics = pkgs.callPackage ./nix/package.nix { };
          default = praisecamp-ics;
        }
      );

      apps = forAllSystems (
        system: pkgs: {
          default = {
            type = "app";
            program = lib.getExe self.packages.${system}.default;
            meta.description = "Serve the calendar on LISTEN_ADDR (default 0.0.0.0:1234)";
          };
        }
      );

      # imports = [ inputs.praisecamp-ics.nixosModules.default ];  services.praisecamp-ics.enable = true;
      nixosModules.default = import ./nix/module.nix;
      nixosModules.praisecamp-ics = self.nixosModules.default;

      checks = forAllSystems (
        system: pkgs:
        {
          # builds the binary and runs the unit tests
          package = self.packages.${system}.default;
        }
        // lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          # boots a VM with the module against a fake copy of the site (needs KVM)
          vm-test = pkgs.testers.runNixOSTest (import ./nix/test.nix { module = self.nixosModules.default; });
        }
      );

      devShells = forAllSystems (
        system: pkgs: {
          default = pkgs.mkShell {
            packages = [
              pkgs.cargo
              pkgs.rustc
              pkgs.clippy
              pkgs.rustfmt
              pkgs.rust-analyzer
            ];
          };
        }
      );
    };
}
