# Ledgers of earlier versions

Each directory is the `ledger/` of a campaign that an earlier version of the
engine ran with the stand-in agents of `tests/agents`, up to the moment it
was killed in the middle of an iteration. The test
`ledgers_of_earlier_versions_are_carried_on` reads them with this version.

| Directory | Written by | What is in it |
|---|---|---|
| `m2` | commit `7038590`, the first engine | two merged iterations, a third in its build phase |
| `m6` | commit `411f4c9`, the last before lanes | the same |
| `m7` | commit `f1455b3`, with three lanes | three merged iterations, three open ones |

Do not write them anew when a test fails: such ledgers exist, and a version
that cannot read them loses campaigns. Add a directory when what the engine
writes changes. `scripts/upgrade.sh --old PATH --dir DIR` leaves one in
`DIR/build/state/ledger`.
