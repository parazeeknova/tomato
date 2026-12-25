{
  description = "Tomato Live — nightly Rust, PostgreSQL 19, and Redis 8.6 development environment";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs = { self, nixpkgs, rust-overlay, flake-utils }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        overlays = [ (import rust-overlay) ];
        pkgs = import nixpkgs {
          inherit system overlays;
        };

        rustToolchain = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;

        isLinux = pkgs.stdenv.hostPlatform.isLinux;

        linuxBuildDeps = pkgs.lib.optionals isLinux [
          pkgs.clang
          pkgs.mold
          pkgs.wild
        ];
      in
      {
        devShells.default = pkgs.mkShell {
          name = "tomato-live-dev";

          buildInputs = [
            rustToolchain

            # Build & native linking acceleration
            pkgs.cmake
            pkgs.pkg-config
            pkgs.openssl
            pkgs.libiconv
            pkgs.sccache
            pkgs.zig

            # Modern Rust developer workflow tools
            pkgs.just
            pkgs.bacon
            pkgs.cargo-nextest
            pkgs.cargo-deny
            pkgs.cargo-audit
            pkgs.cargo-machete
            # nixpkgs' cargo-llvm-cov 0.9.4 currently fails test issue520 in the sandbox.
            (pkgs.cargo-llvm-cov.overrideAttrs (_: { doCheck = false; }))
            pkgs.cargo-chef
            pkgs.cargo-watch
            pkgs.cargo-zigbuild
            pkgs.sqlx-cli
            pkgs.taplo

            # Database & container inspection CLIs (PG19 + Redis 8.6 run via Docker/Testcontainers)
            pkgs.postgresql
            pkgs.redis
            pkgs.jq
            pkgs.curl
          ] ++ linuxBuildDeps;

          RUST_SRC_PATH = "${rustToolchain}/lib/rustlib/src/rust/library";
          RUSTC_WRAPPER = "sccache";
          SCCACHE_CACHE_SIZE = "10G";
          SQLX_OFFLINE = "false";

          shellHook = ''
            # Prefer wild -> mold -> default linker on Linux for fast incremental builds.
            if [ "$(uname -s)" = "Linux" ]; then
              if command -v wild >/dev/null 2>&1; then
                export RUSTFLAGS="''${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-fuse-ld=wild"
                linker="wild"
              elif command -v mold >/dev/null 2>&1; then
                export RUSTFLAGS="''${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-fuse-ld=mold"
                linker="mold"
              else
                linker="default"
              fi
            else
              linker="default"
            fi

            # Load layered env defaults (process env > .env > .env.development).
            set -a
            [ -f .env.development ] && source .env.development
            [ -f .env ] && source .env
            set +a

            echo "Tomato Live dev shell ready"
            echo "  rustc   : $(rustc --version)"
            echo "  linker  : $linker"
            echo "  wrapper : ''${RUSTC_WRAPPER:-none}"
            echo "  version : $(cat VERSION 2>/dev/null || echo unknown)"
            echo "  hints   : just setup_hooks | just dev_up | just check"
          '';
        };
      });
}
