{
  description = "Njalla DNS webhook provider for external-dns";

  inputs = {
    # nixos-unstable-small tracks the same packages as nixos-unstable but
    # advances faster; we need it for the importCargoLock fix that fetches
    # crates from static.crates.io (crates.io/api now 403s the curl UA).
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable-small";
    flake-utils.url = "github:numtide/flake-utils";
    rust-overlay.url = "github:oxalica/rust-overlay";
  };

  outputs = { self, nixpkgs, flake-utils, rust-overlay }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [ (import rust-overlay) ];
        };

        rustToolchain = pkgs.rust-bin.stable.latest.default.override {
          extensions = [ "rust-src" "rust-analyzer" ];
          targets = [ "x86_64-unknown-linux-musl" ];
        };

        # Build the njalla-webhook binary
        njalla-webhook = pkgs.rustPlatform.buildRustPackage {
          pname = "njalla-webhook";
          version = "0.1.0";
          src = ./.;

          cargoLock = {
            lockFile = ./Cargo.lock;
          };

          nativeBuildInputs = [ rustToolchain ];

          # Build for musl target for static linking
          CARGO_BUILD_TARGET = "x86_64-unknown-linux-musl";
          CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER = "${pkgs.pkgsStatic.stdenv.cc}/bin/${pkgs.pkgsStatic.stdenv.cc.targetPrefix}cc";

          # Skip tests during build (can run separately)
          doCheck = false;

          meta = with pkgs.lib; {
            description = "Njalla DNS webhook provider for external-dns";
            homepage = "https://github.com/douglaz/njalla-webhook";
            license = licenses.mit;
          };
        };
      in
      {
        # Package outputs
        packages = {
          default = njalla-webhook;

          # Docker image
          dockerImage = pkgs.dockerTools.buildImage {
            name = "njalla-webhook";
            tag = "latest";

            copyToRoot = pkgs.buildEnv {
              name = "image-root";
              paths = [
                njalla-webhook
                pkgs.wget
                pkgs.cacert
                (pkgs.writeShellScriptBin "njalla-webhook-healthcheck" (builtins.readFile ./healthcheck.sh))
              ];
              pathsToLink = [ "/bin" "/etc" "/share" ];
            };

            config = {
              User = "65532:65532";
              Cmd = [ "/bin/njalla-webhook" ];
              ExposedPorts = {
                "8888/tcp" = {};
              };
              Env = [
                "RUST_LOG=info"
                "WEBHOOK_HOST=all"
                "WEBHOOK_PORT=8888"
                "SSL_CERT_FILE=${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt"
                "PATH=/bin"
              ];
              Labels = {
                "org.opencontainers.image.source" = "https://github.com/douglaz/njalla-webhook";
                "org.opencontainers.image.description" = "Njalla DNS webhook provider for external-dns";
                "org.opencontainers.image.licenses" = "MIT";
              };
              Healthcheck = {
                Test = [ "CMD" "/bin/njalla-webhook-healthcheck" ];
                Interval = 30000000000; # 30 seconds in nanoseconds
                Timeout = 5000000000;   # 5 seconds in nanoseconds
                Retries = 3;
              };
            };
          };
        };

        # Development shell
        devShells.default = pkgs.mkShell {
          packages = with pkgs; [
            rustToolchain
            rust-analyzer
            cargo-watch
            cargo-edit
            cargo-audit
            cargo-outdated

            # Development tools
            just
            bacon
            tokio-console

            # For API testing
            curl
            jq
            httpie
          ];

          RUST_BACKTRACE = "full";
          RUST_LOG = "debug";

          shellHook = ''
            echo "🦀 Njalla Webhook Development Environment"
            echo ""
            echo "Available commands:"
            echo "  cargo build           - Build the project"
            echo "  cargo run             - Run the webhook server"
            echo "  cargo test            - Run tests"
            echo "  cargo watch -x run    - Auto-rebuild on changes"
            echo "  bacon                 - Background rust compiler"
            echo ""
            echo "Build Docker image:"
            echo "  nix build .#dockerImage"
            echo "  docker load < result"
            echo ""

            # Create .env from example if it doesn't exist
            if [ ! -f .env ] && [ -f .env.example ]; then
              cp .env.example .env
              echo "Created .env from .env.example - please configure your Njalla API token"
            fi
          '';
        };

        # Apps for nix run
        apps.default = flake-utils.lib.mkApp {
          drv = njalla-webhook;
        };

        # Checks for CI
        checks = {
          inherit njalla-webhook;

          # Format check
          format = pkgs.runCommand "format-check" {} ''
            cd ${./.}
            ${rustToolchain}/bin/cargo fmt --check
            touch $out
          '';

          # Reuse the package's vendored dependencies and target toolchain.
          clippy = njalla-webhook.overrideAttrs (_: {
            buildPhase = ''
              runHook preBuild
              cargo clippy --locked --offline --all-targets --all-features -- -D warnings
              runHook postBuild
            '';
            installPhase = "mkdir -p $out";
          });
        };
      }
    );
}
