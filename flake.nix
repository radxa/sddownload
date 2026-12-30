{
  description = "Native Rust SemiDrive downloader";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "x86_64-darwin" "aarch64-darwin" ];
      forSystems = nixpkgs.lib.genAttrs systems;
      pkgsFor = system: import nixpkgs { inherit system; };
    in {
      packages = forSystems (system:
        let
          pkgs = pkgsFor system;
          isDarwin = pkgs.stdenv.hostPlatform.isDarwin;
          build = target: target.rustPlatform.buildRustPackage {
            pname = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package.name;
            version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package.version;
            src = pkgs.lib.cleanSourceWith {
              src = ./.;
              filter = path: type:
                pkgs.lib.cleanSourceFilter path type
                && builtins.baseNameOf path != "target";
            };
            cargoLock.lockFile = ./Cargo.lock;
            # libusb1-sys calls sw_vers on macOS and needs the static archive
            # to produce a binary that runs outside the Nix store.
            nativeBuildInputs = [ target.buildPackages.pkg-config ]
              ++ pkgs.lib.optionals isDarwin [
                pkgs.darwin.DarwinTools
                pkgs.darwin.autoSignDarwinBinariesHook
              ];
            buildInputs = [
              (if isDarwin then target.libusb1.override { withStatic = true; } else target.libusb1)
            ];
            env = pkgs.lib.optionalAttrs isDarwin { LIBUSB_STATIC = "1"; };
            # Use Apple's system libiconv before the Darwin fixup hook re-signs the binary.
            postInstall = pkgs.lib.optionalString isDarwin ''
              install_name_tool -change "${target.libiconv}/lib/libiconv.2.dylib" \
                /usr/lib/libiconv.2.dylib "$out/bin/sddownload"
            '';
            doCheck = true;
            cargoBuildFlags = [ "--workspace" ];
            cargoTestFlags = [ "--workspace" ];
            meta.mainProgram = "sddownload";
          };
        in rec {
          sddownload = build pkgs;
          default = sddownload;
        } // nixpkgs.lib.optionalAttrs (nixpkgs.lib.hasSuffix "-linux" system) {
          sddownload-static = build pkgs.pkgsStatic;
        });
      devShells = forSystems (system:
        let pkgs = pkgsFor system;
        in { default = pkgs.mkShell {
          packages = [ pkgs.cargo pkgs.rustc pkgs.rustfmt pkgs.clippy pkgs.pkg-config pkgs.libusb1 ];
          shellHook = ''
            export CARGO_TARGET_DIR="''${CARGO_TARGET_DIR:-''${XDG_CACHE_HOME:-$HOME/.cache}/sddownload/target}"
          '';
        }; });
    };
}
