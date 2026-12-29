"""Census for the checked mainnet snapshot. No database open or recovery."""
import sys
from collections import Counter
from pathlib import Path
from struct import unpack_from

root = Path(sys.argv[1])
chain = root / "chain_history"
names = """headers bodies receipts_v2 canonical_block_hashes block_numbers
transaction_locations block_access_lists execution_witnesses chain_data misc_values
snap_state fullsync_headers pending_blocks invalid_chains bad_blocks account_codes
account_code_metadata""".split()
tables = [Counter() for _ in names]
live = {}
locations = {}


def number(data, pos):
    return unpack_from("<I", data, pos)[0]


def skip(data, pos):
    return pos + 4 + number(data, pos)


def entry(data, pos, tid):
    pos = skip(data, pos)
    tag = data[pos]
    pos += 1
    if tag == 1:
        tables[tid]["inline"] += number(data, pos)
        return skip(data, pos)
    if tag == 2:
        seg, off, size, crc = unpack_from("<IQII", data, pos)
        if tid:
            key = (seg, off)
            assert locations.setdefault(key, (tid, size, crc)) == (tid, size, crc)
        return pos + 20
    assert tag == 3
    return pos


b = (chain / "manifest.bin").read_bytes()
assert b[:4] == b"EDBM" and number(b, 4) == 4 and number(b, 28) == len(names)
p = 40
for tid, table in enumerate(tables):
    rows, deletes, runs = unpack_from("<QII", b, p)
    table["mem_rows"] = rows
    p += 16
    start = p
    for _ in range(rows):
        p = entry(b, p, tid)
    for _ in range(deletes):
        p = skip(b, skip(b, p))
    table["mem"] = p - start
    start = p
    for _ in range(runs):
        resume = b[p + 2]
        p += 3
        if resume:
            p = skip(b, p)
        ranges = number(b, p)
        p += 4
        for _ in range(ranges):
            p = skip(b, skip(b, p))
        files = number(b, p)
        p += 4
        for _ in range(files):
            ident, kind, length = unpack_from("<QBQ", b, p)
            assert kind == tid and ident not in live
            live[ident] = (tid, length)
            p = skip(b, skip(b, p + 30))
        p += 4 + 12 * number(b, p)
    table["descriptors"] = p - start
assert p + 4 == len(b)
print("manifest_fixed", 44 + 16 * len(names), sep="\t")
for file in sorted(chain.glob("idx-*.sst")):
    size = file.stat().st_size
    with file.open("rb") as f:
        f.seek(-80, 2)
        foot = f.read()
    assert foot[:4] == b"EDBI"
    ident, tid = unpack_from("<QI", foot, 8)
    rows, end, bloom_start, bloom, _, index, sparse, blocks = unpack_from("<QQQIIQII", foot, 24)
    assert end == bloom_start and end + bloom == index and index + sparse + 80 == size
    t = tables[tid]
    if ident not in live:
        t["outside_manifest"] += size
        t["outside_files"] += 1
        continue
    assert live.pop(ident) == (tid, size)
    t.update(sst_rows=rows, sst_data=end, bloom=bloom, sparse=sparse, footer=80)
    # Headers are identified by RLP shape below. Tables 3/4 have only short inline values.
    if tid not in (0, 3, 4):
        b = file.read_bytes()
        j = index
        count = 0
        for _ in range(blocks):
            j = skip(b, j)
            p, length = unpack_from("<QI", b, j)
            j += 12
            limit = p + length - 4
            while p < limit:
                p = entry(b, p, tid)
                count += 1
            assert p == limit
        assert count == rows
assert not live
for file in sorted(chain.glob("seg-*.dat")):
    seg = int(file.stem.split("-")[1])
    b = file.read_bytes()
    p = 0
    while p < len(b):
        magic, size, crc = unpack_from("<4sII", b, p)
        assert magic == b"EDBH"
        ref = locations.pop((seg, p), None)
        if ref:
            tid, length, check = ref
            assert (length, check) == (size, crc)
        else:
            # RLP list, parent hash, ommers hash, beneficiary, three roots, bloom.
            h = p + 12
            assert b[h] == 249 and b[h+3] == b[h+36] == 160 and b[h+69] == 148
            assert b[h+189:h+192] == bytes.fromhex("b90100")
            tid = 0
        t = tables[tid]
        t["segment_payload"] += size
        t["segment_frame"] += 12
        p += 12 + size
    assert p == len(b)
assert not locations
fields = "mem_rows mem descriptors sst_rows sst_data bloom sparse footer outside_files outside_manifest segment_payload segment_frame inline".split()
print("table", *fields, sep="\t")
for name, t in zip(names, tables):
    print(name, *(t[k] for k in fields), sep="\t")
total = allocated = 0
for file in sorted(root.rglob("*")):
    if not file.is_file():
        continue
    stat = file.stat()
    total += stat.st_size
    allocated += stat.st_blocks * 512
    if file.suffix not in (".sst",) and not file.name.startswith("seg-"):
        print("file", file.relative_to(root), stat.st_size, sep="\t")
print("files", total, allocated, sep="\t")
# Scan v1 code records, retaining only a partial record across read boundaries.
with (root / "ethrexdb.code").open("rb") as f:
    assert f.read(64)[:8] == b"EDBCODE1"
    partial = b""
    count = payload = 0
    while chunk := f.read(8 << 20):
        b = partial + chunk
        p = 0
        while p + 40 <= len(b):
            n = number(b, p + 32)
            if p + 40 + n > len(b):
                break
            count += 1
            payload += n
            p += 40 + n
        partial = b[p:]
    assert not partial and 64 + count * 40 + payload == f.tell()
    print("code", count, payload, count * 40, 64, sep="\t")
