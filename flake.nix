{
  description = "Ethrex development shell";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    { nixpkgs, rust-overlay, ... }:
    let
      # No x86_64-darwin: nixpkgs dropped it in 26.11.
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];
    in
    {
      devShells = nixpkgs.lib.genAttrs systems (
        system:
        let
          pkgs = import nixpkgs {
            inherit system;
            overlays = [ (import rust-overlay) ];
          };
          inherit (pkgs) lib stdenv;
          rust = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;

          # Release binary used by CI; keep the version in step with
          # .github/actions/install-solc/action.yml.
          solcVersion = "0.8.31";
          solcRelease = {
            x86_64-linux = {
              asset = "solc-static-linux";
              hash = "sha256-oVOQ4kw53NtqfpMvH+xL+652I9qHLh/rzYdqrnprKOo=";
            };
            aarch64-linux = {
              asset = "solc-static-linux-arm";
              hash = "sha256-kN3lng+UN1YdkpSRfqKuG+1R6QAP/MFan2awpjj1qhI=";
            };
            aarch64-darwin = {
              asset = "solc-macos";
              hash = "sha256-/ZQZcs3noIdzxFW+vQKJYmxPSO6h6uH1vDpo9+k/uPc=";
            };
          };
          solc =
            pkgs.runCommand "solc-${solcVersion}"
              {
                src = pkgs.fetchurl {
                  url = "https://github.com/argotorg/solidity/releases/download/v${solcVersion}/${solcRelease.${system}.asset}";
                  inherit (solcRelease.${system}) hash;
                  executable = true;
                };
              }
              ''
                install -Dm755 $src $out/bin/solc
              '';

          # `rocksdb-io-uring` links liburing statically, so the binary has no
          # runtime dependency on liburing.so. nixpkgs deletes the .a on
          # non-static platforms; keep it and drop the shared objects instead.
          liburingStatic = pkgs.liburing.overrideAttrs (_: {
            postInstall = ''
              rm $out/lib/liburing*.so*
              mkdir -p $bin
            '';
          });

          mkDevShell =
            {
              toolchain,
              extraPackages ? [ ],
            }:
            pkgs.mkShell (
              {
                # Nix's cc wrapper adds _FORTIFY_SOURCE, which glibc rejects with a
                # #warning at -O0. jemalloc's configure (tikv-jemalloc-sys, dev
                # profile) probes strerror_r with -Werror, so it fails to configure.
                hardeningDisable = [ "fortify" ];
                packages =
                  (with pkgs; [
                    gnumake
                    cmake
                    pkg-config
                    perl
                    python3
                    protobuf
                    clang
                    git
                    curl
                    rustPlatform.bindgenHook
                  ])
                  ++ [
                    toolchain
                    solc
                  ]
                  ++ extraPackages;
                buildInputs = [ pkgs.openssl ] ++ lib.optional stdenv.hostPlatform.isLinux liburingStatic;
              }
              // lib.optionalAttrs stdenv.hostPlatform.isLinux {
                LIBURING_STATIC = "1";
              }
            );
        in
        {
          default = mkDevShell { toolchain = rust; };

          # PGO (llvm-profdata) and, where CI uses it, post-link BOLT.
          perf = mkDevShell {
            toolchain = rust.override { extensions = [ "llvm-tools" ]; };
            extraPackages = lib.optionals (system == "x86_64-linux") [ pkgs.llvmPackages_20.bolt pkgs.flamegraph ];
          };
        }
      );
    };
}
