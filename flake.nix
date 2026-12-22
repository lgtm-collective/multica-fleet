{
  description = "multica-fleet: per-user Multica machines on Kubernetes";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { nixpkgs, ... }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAll = f: nixpkgs.lib.genAttrs systems (s: f nixpkgs.legacyPackages.${s});
    in {
      devShells = forAll (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [
            cargo rustc rustfmt clippy rust-analyzer gcc pkg-config
            kubectl kubernetes-helm kind shellcheck
            nodejs esbuild python3 jq sccache
          ];
          # Faster builds when several agents work on this repository on one machine (HOME-39,
          # docs/development.md). An already set variable wins; RUSTC_WRAPPER="" turns sccache off.
          shellHook = ''
            # One compile cache for every checkout on the machine: dependencies are compiled once.
            # On fleet machines /data/cache is shared by all agents (the task sandbox binds it).
            # sccache only hits for Rust when the crate sources have the same path, so the cargo
            # home (registry) is shared there as well, not one per agent home.
            dev_cache=$HOME/.cache
            if [ -d /data/cache ] && [ -w /data/cache ]; then
              dev_cache=/data/cache
              export CARGO_HOME="''${CARGO_HOME:-$dev_cache/cargo}"
            fi
            export RUSTC_WRAPPER="''${RUSTC_WRAPPER-sccache}"
            export SCCACHE_DIR="''${SCCACHE_DIR:-$dev_cache/sccache}"
            export SCCACHE_CACHE_SIZE="''${SCCACHE_CACHE_SIZE:-20G}"
            unset dev_cache
            # One server per task, in the task's temp dir: task sandboxes share the network, and a
            # server on the default TCP port would compile for another task without seeing its
            # files. `nix develop` points TMPDIR at a fresh nix-shell.* dir below the task's one.
            sccache_tmp=''${TMPDIR:-/tmp}
            case "''${sccache_tmp##*/}" in nix-shell.*) sccache_tmp=''${sccache_tmp%/*} ;; esac
            export SCCACHE_SERVER_UDS="''${SCCACHE_SERVER_UDS:-$sccache_tmp/sccache-$(id -u).sock}"
            unset sccache_tmp
            # parallel jobs = CPUs nobody else on the machine uses right now
            export CARGO_BUILD_JOBS="''${CARGO_BUILD_JOBS:-$(${pkgs.bash}/bin/bash ${./dev/build-jobs.sh})}"
          '';
        };
      });
    };
}
