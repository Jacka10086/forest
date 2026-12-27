{
  description = "Forest multi-repository CLI and optional Nix integration";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/ac62194c3917d5f474c1a844b6fd6da2db95077d";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      eachSystem = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      lib = import ./nix/lib { inherit (nixpkgs) lib; };
      overlays.default = final: _: {
        forest = final.callPackage ./default.nix { };
      };

      packages = eachSystem (pkgs: rec {
        forest = pkgs.callPackage ./default.nix { };
        default = forest;
      });

      apps = eachSystem (pkgs: {
        default = {
          type = "app";
          program = pkgs.lib.getExe self.packages.${pkgs.system}.forest;
          meta.description = self.packages.${pkgs.system}.forest.meta.description;
        };
      });

      devShells = eachSystem (pkgs: {
        default = pkgs.mkShell {
          FOREST_NIXPKGS_LIB = "${nixpkgs}/lib";
          packages = with pkgs; [
            nix.out
            cargo
            rustc
            rustfmt
            clippy
            git
            nixfmt-rfc-style
            actionlint
          ];
        };
      });
      formatter = eachSystem (pkgs: pkgs.callPackage ./formatter.nix { });

      checks = eachSystem (pkgs: {
        inherit (self.packages.${pkgs.system}) forest;
      });

      nixosModules = {
        forest = ./nix/nixos.nix;
        default = self.nixosModules.forest;
      };
      homeManagerModules.default = ./nix/home-manager.nix;
    };
}
