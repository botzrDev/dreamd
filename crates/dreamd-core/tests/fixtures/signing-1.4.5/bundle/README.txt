dreamd audit bundle (audit-bundle/1.0)
Written 2026-11-29T17:10:10Z by dreamd 1.4.5.

This folder is a copy of one dreamd store's provenance record: the
ledger of what each memory was built from, the stored roots that
commit to it, the removal record of every forget, and any forget
receipts the owner added. It holds ids, hashes and signatures, not
memory content. MANIFEST.json lists every other file with its size
and SHA-256 and is signed with the owner's provenance key.

To check it, with no network:

1. Get dreamd 1.4.5 (or later) from
   https://github.com/botzrDev/dreamd/releases and check the download
   against that release's SHA256SUMS file.
2. In this folder, run:

   dreamd verify --bundle . --key <the owner's public key>

   Ask the owner for their public key through a channel you trust.
   Without --key, any valid signature passes and the key ids are
   printed. The last line is `verify: ok` or `verify: <n> fault(s)`,
   and each fault names the file and line that failed.

What a passing check shows: the files are the ones the manifest lists,
unchanged since the owner signed it, and every stored root and removal
record in them is intact and signed.

What it does not show:
- That a removed memory is gone from every copy. A removal record says
  a forget ran; the forget receipt lists what it could not clear.
- That the key holder was honest. The owner can rewrite the store and
  sign it again. A bundle or receipt you kept from earlier is the
  outside check: its roots must still be in a later bundle.
- That this is the newest record. It is the record as of the time above.

The format is in docs/provenance.md, "Audit bundle".
