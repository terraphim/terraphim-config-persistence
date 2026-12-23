# Fixtures

`persistence-1.23.1.sqlite` is a real store written by the **published**
`terraphim_persistence` 1.23.1 from crates.io, the last 1.x release (1.0.0 to 1.23.1) with
the `sqlite` backend. `../../fixture-gen` produced it:

1. a `settings.toml` with one profile, `[profiles.sqlite]` (`type = "sqlite"`,
   `connection_string = <data>/sqlite/terraphim.db`, `table = "terraphim_kv"`);
2. `TERRAPHIM_SETTINGS_PATH=<that settings> cargo run --release` in
   `fixture-gen`, which saves one `Document` (`fixture-document`) and one
   `Thesaurus` (`Fixture Thesaurus`, one term) through `Persistable::save`;
3. the resulting `terraphim.db` and `terraphim.db-wal` copied here as
   `persistence-1.23.1.sqlite` and `persistence-1.23.1.sqlite-wal`. The
   generator exited without a checkpoint, so the rows are in the write-ahead
   log, as in a real store whose last process did the same; the `-shm` file
   is rebuilt by SQLite and not kept.

The exact `terraphim_persistence` version, the generator commit and the file's
SHA-256 are recorded in the commit that added the file. Regenerate only with
a published 1.x release; never hand-edit the file.
