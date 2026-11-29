# dreamd report

`dreamd report` answers one question for one project: did the same failures come back less often after dreamd wrote a lesson for them?

It is a target for the next release and is not in v1.4.1.

```
dreamd report                    # table
dreamd report --json             # dreamd-report/1.0
dreamd report --share            # the file to send back, hashed keys, no content
```

With a holdout pilot, `--json` writes `dreamd-report/1.1`; see [Holdout pilots](#holdout-pilots).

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

## Holdout pilots

A before and after count can't tell a lesson's effect apart from failures that were already fading. A holdout pilot adds a randomized comparison: for a fixed time, about half of the new lesson clusters get their lesson and the rest have it held back, and `dreamd report` counts repeats in each group.

```
dreamd holdout start             # 28 days, seed from the OS
dreamd holdout start --days 14 --seed <64 hex digits>
dreamd holdout status
```

`start` writes `.agent/.dreamd/holdout/pilot.json` (`holdout-pilot/1.0`, mode 0600 on Unix) and refuses when a pilot exists. It prints `seed_sha256`, the SHA-256 of the seed. Record that hash somewhere dated before the first dream cycle: anyone with the seed can then recompute every assignment and check it matches. `status` prints the dates, the hash and how many clusters each group holds, never which ones.

While the pilot runs:

- **Who is assigned.** Clusters that already had a lesson, or a lesson start in the history, when the pilot started keep it and are never assigned. Every other cluster is assigned the first time a dream cycle writes it a lesson, and keeps that group. Assignments are appended to `.agent/.dreamd/holdout/assignments.jsonl` (`holdout-assignment/1.0`): time, cluster key, stratum, group.
- **How.** Clusters are grouped by how often they failed in the 28 days before assignment (`freq=1-3`, `freq=4-9`, `freq=10+`). Within each group, clusters are paired in order of assignment, and each pair has one served and one held. Which comes first is the low bit of HMAC-SHA256 of the seed over the stratum and pair number, so the split is 1:1 within a stratum and fixed by the seed.
- **What held means.** A held lesson is written to `.agent/.dreamd/holdout/LESSONS.md` and not to `semantic/LESSONS.md`, so it isn't indexed, recalled or served. Its events are pinned and traced in the provenance ledger as a served lesson's are, and `dreamd forget` removes an event from the held file as it does from `LESSONS.md`. A held cluster gets no lesson start in the history.
- **After the end.** Dream cycles route nothing, so the next cycle serves every lesson. The pilot and assignment files stay, so the report can still compare the groups.

The report then has a `holdout` section and `--json` writes `dreamd-report/1.1` (a store with no pilot still writes `1.0`). For each group: clusters, repeats (events in the cluster after its assignment, up to W days, the pilot's end or now, whichever is first), cluster-days observed, repeats per 7 cluster-days, and rough tokens of the lessons agents are served now (bytes over 4). The rate ratio is the served group's rate over the held group's. It also counts every event and every new cluster in the store during the pilot, so a change across the whole project shows up.

While the pilot runs, held clusters are left out of the comparison rows and the excluded list, and the per-cluster list is empty, so the report doesn't show which patterns are held. Once it ends, each assigned cluster is listed with its group. In `--share` those keys are hashed like the others.

What the pilot does not do yet:

- There is no confidence interval or permutation test. The ratio is a count, and with few clusters it can swing a lot.
- At-risk sessions are reported as not recorded until events carry a session.
- One store is one team, and every failure is one class. Results are not pooled across stores.
- The new-cluster and event counts cover the whole store, not each group.
- `dreamd undo-cycle` does not take back held lessons or assignments.
