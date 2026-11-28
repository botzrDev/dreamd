#!/usr/bin/env python3
"""Check dreamd's provenance Merkle vectors against RFC 9162 (DMD-128).

An independent implementation, written from RFC 9162 section 2.1, not from
dreamd's Rust code. It recomputes, for every tree in the vectors file:

- the root, with MTH (section 2.1.1): the tree splits at the largest power of
  two smaller than its size;
- every audit path, with PATH (section 2.1.3.1);
- every path back to the root, with the inclusion check (section 2.1.3.2).

dreamd's tree is RFC 9162's shape with two hash functions of its own:
leaf = SHA-256(event id), node = SHA-256(left || right), with no 0x00 / 0x01
prefixes, and the empty tree is SHA-256 of nothing. Those are passed in, so
the tree shape and the proof algorithm are RFC 9162's.

Usage: python3 scripts/check-proof-vectors.py [path/to/proof-vectors.json]
Also checks every `provenance-proof/1.0` file given after the vectors file:
python3 scripts/check-proof-vectors.py vectors.json proof1.json ...
"""

import hashlib
import json
import sys


def leaf_hash(event_id):
    return hashlib.sha256(event_id.encode("utf-8")).digest()


def node_hash(left, right):
    return hashlib.sha256(left + right).digest()


def split(n):
    """The largest power of two smaller than n (n > 1)."""
    k = 1
    while k * 2 < n:
        k *= 2
    return k


def mth(leaves):
    """RFC 9162 2.1.1, over already-hashed leaves."""
    n = len(leaves)
    if n == 0:
        return hashlib.sha256(b"").digest()
    if n == 1:
        return leaves[0]
    k = split(n)
    return node_hash(mth(leaves[:k]), mth(leaves[k:]))


def path(m, leaves):
    """RFC 9162 2.1.3.1: the audit path for leaf m."""
    n = len(leaves)
    if n == 1:
        return []
    k = split(n)
    if m < k:
        return path(m, leaves[:k]) + [mth(leaves[k:])]
    return path(m - k, leaves[k:]) + [mth(leaves[:k])]


def root_from_path(leaf, index, size, proof):
    """RFC 9162 2.1.3.2, returning the computed root or None."""
    if index >= size:
        return None
    fn, sn, r = index, size - 1, leaf
    for p in proof:
        if sn == 0:
            return None
        if fn & 1 or fn == sn:
            r = node_hash(p, r)
            if not fn & 1:
                while not fn & 1 and fn != 0:
                    fn >>= 1
                    sn >>= 1
        else:
            r = node_hash(r, p)
        fn >>= 1
        sn >>= 1
    return r if sn == 0 else None


def check_vectors(doc):
    failures = 0
    checked = 0
    for tree in doc["trees"]:
        ids = tree["leaves"]
        if ids != sorted(set(ids), key=lambda s: s.encode("utf-8")):
            print(f"FAIL size={len(ids)}: leaves are not unique and byte-sorted")
            failures += 1
            continue
        leaves = [leaf_hash(i) for i in ids]
        root = mth(leaves)
        if root.hex() != tree["root"]:
            print(f"FAIL size={len(ids)}: root {tree['root']} != RFC 9162 {root.hex()}")
            failures += 1
        for m, want in enumerate(tree["paths"]):
            got = [h.hex() for h in path(m, leaves)]
            if got != want:
                print(f"FAIL size={len(ids)} leaf={m}: path differs from RFC 9162 PATH")
                failures += 1
            back = root_from_path(leaves[m], m, len(leaves), [bytes.fromhex(h) for h in want])
            if back != root:
                print(f"FAIL size={len(ids)} leaf={m}: path does not lead to the root")
                failures += 1
            checked += 1
    return failures, checked


def check_proof_file(name):
    with open(name, encoding="utf-8") as f:
        proof = json.loads(f.read())
    if proof.get("schema_version") != "provenance-proof/1.0":
        print(f"FAIL {name}: not a provenance-proof/1.0 file")
        return 1
    root = root_from_path(
        leaf_hash(proof["event_id"]),
        proof["leaf_index"],
        proof["tree_size"],
        [bytes.fromhex(h) for h in proof["path"]],
    )
    if root is None or root.hex() != proof["stored_root"]["root"]:
        print(f"FAIL {name}: path does not lead to the stored root")
        return 1
    print(f"ok {name}: event={proof['event_id']} root={root.hex()} (path only; signature not checked here)")
    return 0


def main(argv):
    vectors = argv[1] if len(argv) > 1 else "crates/dreamd-core/tests/vectors/proof-vectors.json"
    with open(vectors, encoding="utf-8") as f:
        doc = json.load(f)
    failures, checked = check_vectors(doc)
    for name in argv[2:]:
        failures += check_proof_file(name)
    if failures:
        print(f"{failures} failure(s)")
        return 1
    print(f"ok: {len(doc['trees'])} trees, {checked} audit paths agree with RFC 9162")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
