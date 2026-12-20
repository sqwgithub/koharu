use crate::Result;
use rusqlite::Connection;

pub(super) fn migrate(tx: &Connection) -> Result<()> {
    // Fork files from 1.2 through 1.7 predate upstream's meta column.
    if !tx.column_exists(None, "project", "meta")? {
        super::v1_2_0::migrate(tx)?;
    }
    // write_diff restores glossary_input after removing the legacy filter.
    tx.execute_batch("DROP TABLE IF EXISTS project_options;
    CREATE TABLE IF NOT EXISTS suggestion_reviews(id INTEGER PRIMARY KEY CHECK(id = 1), reviews TEXT NOT NULL) STRICT;
    CREATE TABLE project_options(id INTEGER PRIMARY KEY CHECK(id = 1), glossary_input TEXT) STRICT;
    CREATE TABLE IF NOT EXISTS glossary(id INTEGER PRIMARY KEY CHECK(id = 1), entries TEXT NOT NULL) STRICT;
    CREATE TABLE IF NOT EXISTS glossary_candidates(id INTEGER PRIMARY KEY CHECK(id = 1), entries TEXT NOT NULL) STRICT;
    CREATE TABLE IF NOT EXISTS external_images(hash TEXT PRIMARY KEY, source TEXT NOT NULL) STRICT;")?;
    Ok(())
}
