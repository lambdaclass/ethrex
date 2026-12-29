"""Strip pprof signal-handler frames and count interrupted user-space leaves."""
import sys
from collections import Counter
from pathlib import Path


def fold(raw, out):
    stacks = Counter()
    leaves = Counter()
    with raw.open() as lines:
        for line in lines:
            stack, count = line.rstrip().rsplit(" ", 1)
            frames = stack.split(";")
            while len(frames) > 1 and "pprof::" in frames[-1]:
                frames.pop()
            if len(frames) == 1:
                frames.append("[unresolved]")
            leaves[frames[-1]] += int(count)
            stacks[";".join(frames)] += int(count)
    if not stacks:
        raise ValueError("no CPU samples")
    with (out / "cpu.folded").open("w") as file:
        for stack, count in stacks.most_common():
            print(stack, count, file=file)
    total = leaves.total()
    with (out / "hot.txt").open("w") as file:
        for name, count in leaves.most_common():
            print(count, f"{count/total:.2%}", name, file=file)


if __name__ == "__main__":
    fold(Path(sys.argv[1]), Path(sys.argv[2]))
