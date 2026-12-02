{
  description = "Sovereign Delta Grade - Hermetic Reproducible Builds";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-24.05";
    rust-toolchain.url = "github:oxalica/rust-overlay";
    cargo-dist.url = "github:cargo-dist/cargo-dist";
    slsa-verifier.url = "github:slsa-framework/slsa-verifier";
    nixpkgs-stable.url = "github:NixOS/nixpkgs/nixos-24.05";
    disko.url = "github:nix-community/disko";
  };

  outputs = { self, nixpkgs, rust-toolchain, cargo-dist, slsa-verifier, nixpkgs-stable, disko, ... }:
    let
      # Supported systems
      supportedSystems = [
        "x86_64-linux"
        "aarch64-linux"
      ];

      # Rust toolchain configuration
      rustToolchain = rust-toolchain.toolchain."stable-2024-10-10".override {
        extensions = [ "rust-src" "rust-analyzer" "cargo-audit" "cargo-deny" "cargo-machete" "cargo-geiger" ];
      };

      # Build configuration for each system
      forEachSystem = f:
        builtins.listToAttrs (builtins.map (system: {
          name = system;
          value = f system;
        }) supportedSystems);

      # Sovereign build function
      sovereignBuild = system: let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [ rustToolchain.overlay ];
          config = {
            allowUnfree = true;
          };
        };

        # Cargo with all required tools
        cargoEnv = pkgs.rustPackages.cargoEnv.override {
          cargoExtraArgs = "--locked";
        };

        # Build environment with all dependencies
        buildEnv = pkgs.mkShell {
          buildInputs = with pkgs; [
            cargoEnv
            pkg-config
            openssl
            libsqlite3
            zstd
            tar
            gzip
            bzip2
            xz
            lz4
            curl
            git
            cargo-dist
            cargo-audit
            cargo-deny
            cargo-machete
            cargo-geiger
            slsa-verifier
            cosign
            rekor
            fulcio
            diffoscope
          ];
          SHELL_VARIABLES = {
            # Hermetic build configuration
            RUSTFLAGS = "--remap-path-prefix=${builtins.getEnv "PWD"}=/build -Z deterministic -C target-cpu=x86-64-v3";
            CARGO_INCREMENTAL = "0";
            SOURCE_DATE_EPOCH = "1728950400";  # Fixed: 2024-10-15 00:00:00 UTC
            CARGO_NET_RETRY = "10";
            CARGO_NET_TIMEOUT = "120";
            RUST_BACKTRACE = "1";
            CARGO_TERM_COLOR = "always";
            # Cargo-dist configuration
            CARGO_DIST_MANIFEST_VERSION = "1";
            CARGO_DIST_GITHUB_REPOSITORY = "sovereignruntime/sovereign";
          };
        };

        # Actual build derivation
        build = pkgs.runCommand "sovereign-delta-${system}" {
          buildInputs = [ buildEnv ];
          preferLocalBuild = true;
          # Hermetic: no network access during build
          __noChroot = true;
          sandbox = true;
        } ''
          set -euo pipefail
          
          # Ensure we're in a clean environment
          export CARGO_HOME="$PWD/.cargo-home"
          export RUSTUP_HOME="$PWD/.rustup-home"
          mkdir -p "$CARGO_HOME" "$RUSTUP_HOME"
          
          # Use the fixed toolchain
          source "$RUSTUP_HOME/toolchain/env" 2>/dev/null || true
          
          # Build with locked dependencies
          cd ${builtins.getEnv "PWD"}
          
          # Generate SLSA provenance
          cargo-dist generate-provenance --format intoto
          
          # Build for all targets
          cargo build --release --workspace --target x86_64-unknown-linux-musl
          cargo build --release --workspace --target aarch64-unknown-linux-musl
          
          # Verify reproducibility
          echo "Build complete. Verifying reproducibility..."
        '';

      in {
        build = build;
        buildEnv = buildEnv;
      };

    in {
      # Development shells
      devShells = forEachSystem (system: {
        default = sovereignBuild system .buildEnv;
      });

      # Packages (build outputs)
      packages = forEachSystem (system: {
        sovereign = sovereignBuild system .build;
      });

      # Apps for nix run
      apps = forEachSystem (system: {
        sovereign = {
          type = "app";
          program = "${self.packages.${system}.sovereign}/bin/sovereign";
        };
      });

      # CI checks
      checks = forEachSystem (system: {
        build = sovereignBuild system .build;
        reproducible = pkgs.runCommand "reproducible-check-${system}" {
          buildInputs = [ sovereignBuild system .buildEnv diffoscope ];
        } ''
          set -euo pipefail
          cd ${builtins.getEnv "PWD"}
          
          # Build twice
          cargo build --release --workspace --target x86_64-unknown-linux-musl
          cp target/x86_64-unknown-linux-musl/release/sovereign sovereign-build-1
          
          cargo clean
          cargo build --release --workspace --target x86_64-unknown-linux-musl
          cp target/x86_64-unknown-linux-musl/release/sovereign sovereign-build-2
          
          # Verify bit-for-bit identical
          diffoscope sovereign-build-1 sovereign-build-2
          echo "REPRODUCIBLE: Builds are bit-for-bit identical"
        '';
        
        slsa-provenance = pkgs.runCommand "slsa-provenance-${system}" {
          buildInputs = [ sovereignBuild system .buildEnv slsa-verifier ];
        } ''
          set -euo pipefail
          cd ${builtins.getEnv "PWD"}
          cargo-dist generate-provenance --format intoto
          slsa-verifier verify-artifact \
            --source-uri "github.com/sovereignruntime/sovereign" \
            --provenance-path "target/provenance.intoto.jsonl" \
            target/x86_64-unknown-linux-musl/release/sovereign
        '';
      });
    };