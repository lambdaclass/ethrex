#!/usr/bin/env bash
# From the ethrex checkout, via lab run/submit --untracked -- bash research/disk/run.sh ...
set -euo pipefail
export NIX_CONFIG='experimental-features = nix-command flakes'
pkgs=github:NixOS/nixpkgs/c6886d43ba48ee635b6fdd0959ce725b4d72efd2
if [[ -z ${DISK_INNER:-} ]]; then
  export DISK_INNER=1
  exec nix shell "$pkgs"#{rustc,gcc,util-linux,python3,findutils,coreutils,zstd} -c unshare -rm bash "$0" "$@"
fi
cd research/disk
base=/var/lib/t3-agents/datasets/ethrex-mainnet/26723627-174b3f6
mount --bind "$base" "$base"
mount -o remount,bind,ro "$base"
root="$base/db/mainnet"
listing() { find "$root" -printf '%P %s %b %T@ %C@ %A@ %m\n' | sort; }
listing > ../before
for pass in "$@"; do
  case "$pass" in
  state|code)
    input=ethrexdb.dat
    if [[ $pass == code ]]; then input=ethrexdb.code; fi
    z=$(nix build --no-link --print-out-paths "$pkgs#zstd.out")
    rustc --edition 2021 -O -C target-cpu=native -L "$z/lib" "$pass.rs" -o ../scan
    LD_LIBRARY_PATH="$z/lib" ../scan "$root/$input" "${SLURM_CPUS_PER_TASK:-4}" | tee "$LAB_RESULTS/$pass.tsv" ;;
  history) python3 history.py "$root" | tee "$LAB_RESULTS/history.tsv" ;;
  *) exit 1 ;;
  esac
done
listing > ../after
cmp ../before ../after
echo "Inventory unchanged"
