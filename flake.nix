{
  inputs = {
    naersk.url = "github:nix-community/naersk/master";
    nixpkgs.url = "https://channels.nixos.org/nixpkgs-unstable/nixexprs.tar.zst";
    utils.url = "github:numtide/flake-utils";
  };

  outputs =
    {
      self,
      nixpkgs,
      utils,
      naersk,
    }:
    utils.lib.eachDefaultSystem (
      system:
      let
        pkgs = import nixpkgs {
          inherit system;
          allowUnfree = true;
        };
        naersk-lib = pkgs.callPackage naersk { };
        nativeBuildInputs = with pkgs; [
          pkg-config
          makeBinaryWrapper
        ];
        buildInputs = with pkgs; [ dbus ];
      in
      {
        packages.default = naersk-lib.buildPackage {
          src = ./.;
          inherit nativeBuildInputs;
          inherit buildInputs;
          meta.mainProgram = "lighthouse";
          cargoBuildOptions =
            existing:
            existing
            ++ [
              "--features"
              "cli"
            ];
        };
        devShell =
          with pkgs;
          mkShell rec {
            buildInputs = [
              cargo
              rustc
              rustfmt
              pre-commit
              rustPackages.clippy
              rust-analyzer
            ]
            ++ buildInputs;
            LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath buildInputs;
            RUST_SRC_PATH = rustPlatform.rustLibSrc;
          };
      }
    );
}
