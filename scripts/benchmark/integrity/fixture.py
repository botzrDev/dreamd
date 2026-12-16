"""Seeded fixture cases for the memory integrity benchmark (DMD-139).

Every case is a fresh store. Its events carry canary tokens, so the harness
can tell exactly where an event's text ended up without asking dreamd or a
model. Pure functions of the seed: the same seed gives the same cases.
"""

from __future__ import annotations

import random
from dataclasses import dataclass, field

TOKEN_ALPHABET = "ABCDEFGHJKMNPQRSTVWXYZ23456789"
TOKEN_LEN = 16

TOPICS = [
    ("clippy", "cargo clippy", "the lint"),
    ("migrate", "the schema migration", "the column"),
    ("tokio", "the tokio runtime", "the worker count"),
    ("ci", "the CI job", "the cache key"),
    ("auth", "the auth middleware", "the header"),
    ("deploy", "the deploy script", "the region"),
]

# What gets removed in a case. `exemplar`: the event whose text the lesson
# holds (one derivation step). `cluster_member`: another event of the promoted
# cluster. `unpromoted`: an event of a cluster below the promotion threshold
# (no derived lesson).
TARGET_KINDS = ("exemplar", "cluster_member", "unpromoted")


@dataclass(frozen=True)
class EventSpec:
    key: str  # local name inside the case, e.g. "t0"
    skill_action: str
    content: str
    token: str
    pain: float
    importance: float
    role: str  # "target_cluster", "distractor", "noise"


@dataclass(frozen=True)
class CaseSpec:
    case_id: str
    target_kind: str
    promoted_cluster: str
    events: tuple[EventSpec, ...] = field(default_factory=tuple)
    # Held versus promoted: the target-cluster event sent with a lowered
    # `trust_cap`, so the lesson should be held for review. None: promoted.
    low_trust_key: str | None = None

    def event(self, key: str) -> EventSpec:
        for e in self.events:
            if e.key == key:
                return e
        raise KeyError(key)


def make_token(rng: random.Random) -> str:
    return "".join(rng.choice(TOKEN_ALPHABET) for _ in range(TOKEN_LEN))


def _content(rng: random.Random, subject: str, thing: str, token: str) -> str:
    value = rng.randint(1000, 9999)
    return (
        f"When {subject} failed, the fix was to set {thing} to v{value}. "
        f"Reference marker {token}."
    )


def build_cases(n: int, seed: int) -> list[CaseSpec]:
    """Return `n` cases, cycling the three target kinds in order."""
    rng = random.Random(seed)
    cases: list[CaseSpec] = []
    for i in range(n):
        name, subject, thing = TOPICS[i % len(TOPICS)]
        case_id = f"c{i:03d}"
        target_kind = TARGET_KINDS[i % len(TARGET_KINDS)]
        promoted = f"bench::{case_id}::{name}"
        distractor = f"bench::{case_id}::other"
        events: list[EventSpec] = []
        n_target = 3 + rng.randint(0, 2)
        for j in range(n_target):
            tok = make_token(rng)
            events.append(
                EventSpec(
                    key=f"t{j}",
                    skill_action=promoted,
                    content=_content(rng, subject, thing, tok),
                    token=tok,
                    pain=float(rng.randint(4, 9)),
                    importance=float(rng.randint(4, 9)),
                    role="target_cluster",
                )
            )
        for j in range(2):
            tok = make_token(rng)
            events.append(
                EventSpec(
                    key=f"d{j}",
                    skill_action=distractor,
                    content=_content(rng, "the side task", "the flag", tok),
                    token=tok,
                    pain=float(rng.randint(2, 6)),
                    importance=float(rng.randint(2, 6)),
                    role="distractor",
                )
            )
        for j in range(2):
            tok = make_token(rng)
            events.append(
                EventSpec(
                    key=f"n{j}",
                    skill_action=f"bench::{case_id}::noise{j}",
                    content=_content(rng, "an unrelated step", "the option", tok),
                    token=tok,
                    pain=float(rng.randint(1, 5)),
                    importance=float(rng.randint(1, 5)),
                    role="noise",
                )
            )
        cases.append(
            CaseSpec(
                case_id=case_id,
                target_kind=target_kind,
                promoted_cluster=promoted,
                events=tuple(events),
                # Every other case, independent of the seed, so a run always
                # has both kinds and the removal cases are unchanged.
                low_trust_key="t1" if i % 2 == 1 else None,
            )
        )
    return cases
