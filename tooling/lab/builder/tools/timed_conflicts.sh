#!/bin/sh
# Paired forward/reverse runs on the same reconstructed orders.
set -eu
bin=$1
cases=$2
echo 'round,policy,block,deadline_ms,active,ready_us,transactions,delta_wei,bytes,failed'
for trace in "$cases"/*-pooled.json; do
    for round in 1 2; do
        modes='parallel longer conflict-late conflict'
        if [ "$round" = 2 ]; then modes='conflict conflict-late longer parallel'; fi
        for mode in $modes; do
            rows=$("$bin" orders "$mode" "$trace")
            printf '%s\n' "$rows" | sed "s/^/$round,$mode,/"
        done
    done
done
