"""mutate.py <file> <output directory>: writes one copy of the file per line of mutants.txt that is
about it, each with one planted bug, and prints its name and the proof that must reject it."""

import pathlib
import sys

source, out = map(pathlib.Path, sys.argv[1:])
text = source.read_text()
for line in pathlib.Path(__file__).with_name("mutants.txt").read_text().splitlines():
    if line.startswith("#"):
        continue
    # " || " is Solidity too, so only " | " divides.
    name, file, proof, old, new = (part.strip() for part in (line + " ").split(" | "))
    if file != source.name:
        continue
    assert old in text, f"{name}: text not found"
    (out / name).mkdir(parents=True, exist_ok=True)
    at = text.rindex(old)
    (out / name / file).write_text(text[:at] + new + text[at + len(old) :])
    print(name, proof)
