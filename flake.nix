{
  description = "edgee - Rust CLI";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    # Upstream Rust binaries, with the LLVM each release ships with. nixpkgs' rustc
    # links the system LLVM, which can lag behind the one std's intrinsics are written
    # for: candle (`--features reflex`) then fails on `llvm.x86.avx512.vpdpbusd.512`.
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, flake-utils, rust-overlay }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [ rust-overlay.overlays.default ];
        };
        rust = pkgs.rust-bin.stable.latest.default.override {
          extensions = [ "rust-src" "rust-analyzer" "clippy" "rustfmt" ];
        };
        rustPlatform = pkgs.makeRustPlatform {
          cargo = rust;
          rustc = rust;
        };
      in
      {
        packages.default = rustPlatform.buildRustPackage {
          pname = "edgee";
          version = "0.1.0";
          src = ./.;

          cargoLock.lockFile = ./Cargo.lock;

          nativeBuildInputs = with pkgs; [ pkg-config ];
          buildInputs = with pkgs; [ openssl ]
            ++ lib.optionals stdenv.hostPlatform.isDarwin [ libiconv ];

          doCheck = false;
        };

        devShells.default = pkgs.mkShell {
          packages = with pkgs; [
            rust
            pkg-config
            openssl
            gnumake
          ];
        };
      });
}
