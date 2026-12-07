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
      in
      {
        defaultPackage = naersk-lib.buildPackage ./.;
        devShell =
          with pkgs;
          mkShell rec {
            buildInputs = [
              cargo
              rustc
              rustfmt
              pre-commit
              pkg-config
              dbus
              rustPackages.clippy
              rust-analyzer
            ];
            LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath buildInputs;
            RUST_SRC_PATH = rustPlatform.rustLibSrc;
          };
      }
    );
}
