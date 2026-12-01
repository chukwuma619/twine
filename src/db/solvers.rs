use super::Db;
use anyhow::{Result, bail};
use rusqlite::params;

impl Db {
    pub fn list_solvers(&self) -> Result<Vec<crate::types::PublishedSolver>> {
        let conn = self.conn.lock().expect("db");
        let mut stmt = conn.prepare("SELECT pubkey, permission FROM solvers ORDER BY pubkey")?;
        let rows = stmt.query_map([], |row| {
            Ok(crate::types::PublishedSolver {
                pubkey: row.get(0)?,
                permission: row.get(1)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn solver_permission(
        &self,
        pubkey: &str,
    ) -> Result<Option<crate::types::SolverPermission>> {
        let conn = self.conn.lock().expect("db");
        let mut stmt = conn.prepare("SELECT pubkey, permission FROM solvers")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (stored, permission) = row?;
            if crate::state::same_nostr(&stored, pubkey) {
                return Ok(crate::types::SolverPermission::parse(&permission));
            }
        }
        Ok(None)
    }

    pub fn insert_solver(
        &self,
        pubkey: &str,
        permission: crate::types::SolverPermission,
    ) -> Result<()> {
        if self.solver_permission(pubkey)?.is_some() {
            bail!("solver is already appointed");
        }
        let conn = self.conn.lock().expect("db");
        conn.execute(
            "INSERT INTO solvers (pubkey, permission) VALUES (?1, ?2)",
            params![pubkey, permission.as_str()],
        )?;
        Ok(())
    }

    pub fn set_solver_permission(
        &self,
        pubkey: &str,
        permission: crate::types::SolverPermission,
    ) -> Result<()> {
        let Some(stored) = self.solver_pubkey(pubkey)? else {
            bail!("solver is not appointed");
        };
        let conn = self.conn.lock().expect("db");
        let updated = conn.execute(
            "UPDATE solvers SET permission = ?1 WHERE pubkey = ?2",
            params![permission.as_str(), stored],
        )?;
        if updated != 1 {
            bail!("solver is not appointed");
        }
        Ok(())
    }

    pub fn remove_solver(&self, pubkey: &str) -> Result<()> {
        let Some(stored) = self.solver_pubkey(pubkey)? else {
            bail!("solver is not appointed");
        };
        let conn = self.conn.lock().expect("db");
        conn.execute("DELETE FROM solvers WHERE pubkey = ?1", params![stored])?;
        Ok(())
    }

    pub(crate) fn solver_pubkey(&self, pubkey: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().expect("db");
        let mut stmt = conn.prepare("SELECT pubkey FROM solvers")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        for row in rows {
            let stored = row?;
            if crate::state::same_nostr(&stored, pubkey) {
                return Ok(Some(stored));
            }
        }
        Ok(None)
    }
}
