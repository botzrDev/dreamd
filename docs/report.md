# dreamd report

`dreamd report` answers one question for one project: did the same failures come back less often after dreamd wrote a lesson for them?

It is a target for the next release and is not in v1.4.1.

```
dreamd report                    # table
dreamd report --json             # dreamd-report/1.0
dreamd report --share            # the file to send back, hashed keys, no content
```

Flags: `--window 28d` (also `4w` or `28`, 1 to 365 days), `--since YYYY-MM-DD`, `--min-pain 0` (0 to 10), `--harness NAME` (repeat for more). `--json` and `--share` cannot be used together.

The command reads the store and changes nothing in it. It takes no lock, needs no daemon and makes no network call. The only file it writes is the salt for `--share`.

## The metric

A cluster is a cluster key plus every key under it (`rust::clippy` counts `rust::clippy::needless_return`, not `rust::clippyx`). An event counts when its pain is at least `--min-pain` and its harness is one of the `--harness` values, when any are given.

- **Lesson clusters.** For each cluster that got a lesson, T0 is when the lesson first started. Before is the W days ending at T0. After is the W days starting at T0, cut short at the lesson's end or now, whichever comes first. W is `--window`, 28 days by default.
- **Rate.** Events per 7 days in each window.
- **Pooled change.** The before and after counts and days are summed over the group, then turned into one rate each. Change is after over before, as a percent.
- **Comparison clusters.** Clusters that were promoted but never got a lesson. T0 is the first promotion. The same windows and pooling apply.
- **Headline.** The lesson group's pooled change minus the comparison group's pooled change, in points. A cluster whose after window is under 14 days (or under W, if W is shorter) is listed with `*` and left out of the headline.

The comparison group is what keeps the headline honest: if failures fall everywhere, for example because the team moved off that code, both groups fall and the difference stays near zero.

Clusters are listed under `excluded` when:

- **history unknown.** A lesson or promotion exists but no record says when it started.
- **before since.** T0 is before `--since`.
- **overlaps a lesson cluster.** A comparison cluster sits under a lesson cluster or above one, so its events would be counted twice.

## Lesson history

Every dream cycle and `dreamd forget` appends to `.agent/.dreamd/report/lessons.jsonl`, inside the same commit as `LESSONS.md`, so a crash leaves both or neither. Each line is `{"schema_version":"lesson-history/1.0","at":"…","cluster_key":"…","change":"started|ended|promoted"}`. With `lesson_clusters` above 1, a commit can start and end several clusters at once: each cluster that gains a section starts, each that loses one ends, and one that keeps its section writes nothing. Lines hold no event id and no text, so `dreamd forget`'s rescan has nothing to find there.

Stores that ran before this file existed are rebuilt from git: each `dreamd: cycle` commit's `LESSONS.md` gives starts and ends, and promotions are replayed from the log and the decay archive as of each commit. Git marks are used only for time before the file's first line. With neither, the report says so and lists the clusters as history unknown.

## The share file

`--share` prints the same JSON with every cluster key and harness replaced by `hmac:` and the HMAC-SHA256 of the key under the project's salt, and the project name left out. It holds counts, rates and dates only: no event text, no event ids, no lesson text. The salt is 32 random bytes in `.agent/.dreamd/report/salt` (mode 0600 on Unix), written the first time and reused after, so the same cluster has the same hash in every share file from that project and a different hash in every other project. Keep the salt private: anyone with it can test a guessed key against the hash.

The share file is not signed. It shows what the store says, not proof that the store was not edited.
