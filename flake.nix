{
  description = "Timba - a minimal image viewer with animated GIF support";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      packages = forAllSystems (pkgs: {
        timba = pkgs.callPackage ./package.nix { };
        default = self.packages.${pkgs.stdenv.hostPlatform.system}.timba;
      });

      overlays.default = final: prev: {
        timba = final.callPackage ./package.nix { };
      };

      apps = forAllSystems (pkgs: {
        default = {
          type = "app";
          program = "${self.packages.${pkgs.stdenv.hostPlatform.system}.timba}/bin/timba";
        };
      });

      devShells = forAllSystems (pkgs:
        let
          timba = self.packages.${pkgs.stdenv.hostPlatform.system}.timba;
        in
        {
          default = pkgs.mkShell {
            inputsFrom = [ timba ];
            nativeBuildInputs = with pkgs; [ cargo rustc rustfmt clippy ];
            shellHook = ''
              export LD_LIBRARY_PATH="${pkgs.lib.makeLibraryPath timba.runtimeLibs}''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
            '';
          };
        });
    };
}
