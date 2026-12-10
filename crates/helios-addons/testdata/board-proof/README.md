# The board proof's add-on

Not shipped. One shell process that records what HeliOS gave it (`state/given`: version, port claim, config) and
marks itself alive (`state/alive`). Two versions of one tree, for update and rollback:

    helios-addon-pack testdata/board-proof/0.1.0 testdata/board-proof/tree OUT
    helios-addon-pack testdata/board-proof/0.2.0 testdata/board-proof/tree OUT

with `ATLAS_BENCH_SEED_FILE` in the command's environment only. A tampered copy is either package with one byte
changed.
