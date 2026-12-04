use super::Db;
use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, params};

/// Unpaid rows are removed once Fiber reports the invoice expired or cancelled.
/// Paid rows stay, so the shannons can be summed later.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Donation {
    pub payment_hash: String,
    pub invoice: String,
    pub shannons: u128,
    pub created_at: i64,
    pub expires_at: i64,
}

impl Db {
    pub(crate) fn insert_donation(&self, row: &Donation) -> Result<()> {
        let shannons = i64::try_from(row.shannons).context("donation amount does not fit")?;
        let conn = self.conn.lock().expect("db");
        conn.execute(
            "INSERT INTO donations
                (payment_hash, invoice, shannons, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                row.payment_hash,
                row.invoice,
                shannons,
                row.created_at,
                row.expires_at,
            ],
        )?;
        Ok(())
    }

    /// Marks a donation paid. A second call for the same hash changes nothing.
    pub(crate) fn mark_donation_paid(&self, payment_hash: &str, paid_at: i64) -> Result<bool> {
        let conn = self.conn.lock().expect("db");
        let changed = conn.execute(
            "UPDATE donations SET paid_at = ?1 WHERE payment_hash = ?2 AND paid_at IS NULL",
            params![paid_at, payment_hash],
        )?;
        Ok(changed == 1)
    }

    /// Shannons of donations Fiber has settled. Unpaid invoices are not included.
    pub(crate) fn donated_shannons(&self) -> Result<u128> {
        let conn = self.conn.lock().expect("db");
        let total: Option<i64> = conn.query_row(
            "SELECT SUM(shannons) FROM donations WHERE paid_at IS NOT NULL",
            [],
            |row| row.get(0),
        )?;
        match total {
            None => Ok(0),
            Some(value) => u128::try_from(value).context("donated total does not fit"),
        }
    }

    /// Unpaid invoices whose own expiry has passed. The caller asks Fiber before deleting.
    pub(crate) fn expired_unpaid(&self, now: i64, limit: usize) -> Result<Vec<String>> {
        let conn = self.conn.lock().expect("db");
        let mut stmt = conn.prepare(
            "SELECT payment_hash FROM donations
             WHERE paid_at IS NULL AND expires_at <= ?1
             ORDER BY expires_at
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![now, limit as i64], |row| row.get(0))?;
        rows.collect::<Result<Vec<_>, _>>()
            .context("list expired donations")
    }

    /// Removes an invoice that was never paid. A paid row is left alone.
    pub(crate) fn delete_unpaid_donation(&self, payment_hash: &str) -> Result<()> {
        let conn = self.conn.lock().expect("db");
        conn.execute(
            "DELETE FROM donations WHERE payment_hash = ?1 AND paid_at IS NULL",
            params![payment_hash],
        )?;
        Ok(())
    }

    pub(crate) fn get_donation(&self, payment_hash: &str) -> Result<Option<Donation>> {
        let conn = self.conn.lock().expect("db");
        let row = conn
            .query_row(
                "SELECT payment_hash, invoice, shannons, created_at, expires_at
                 FROM donations WHERE payment_hash = ?1",
                params![payment_hash],
                |row| {
                    Ok(Donation {
                        payment_hash: row.get(0)?,
                        invoice: row.get(1)?,
                        shannons: super::read_shannons(row.get(2)?, 2)?,
                        created_at: row.get(3)?,
                        expires_at: row.get(4)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    fn row(hash: &str, shannons: u128, expires_at: i64) -> Donation {
        Donation {
            payment_hash: hash.to_string(),
            invoice: format!("fibt1{hash}"),
            shannons,
            created_at: 1,
            expires_at,
        }
    }

    #[test]
    fn paid_donations_stay_and_add_up() {
        let db = Db::open_in_memory().expect("db");
        let paid = format!("0x{}", "aa".repeat(32));
        let expired = format!("0x{}", "bb".repeat(32));
        db.insert_donation(&row(&paid, 100_000_000, 10))
            .expect("paid");
        db.insert_donation(&row(&expired, 200_000_000, 10))
            .expect("expired");
        assert!(db.mark_donation_paid(&paid, 20).expect("mark"));
        assert!(!db.mark_donation_paid(&paid, 21).expect("mark again"));

        let due = db.expired_unpaid(10, 10).expect("due");
        assert_eq!(due, vec![expired.clone()]);
        db.delete_unpaid_donation(&paid).expect("paid stays");
        db.delete_unpaid_donation(&expired).expect("drop");

        assert!(db.get_donation(&paid).expect("read").is_some());
        assert!(db.get_donation(&expired).expect("read").is_none());
        assert_eq!(db.donated_shannons().expect("sum"), 100_000_000);
        assert!(db.expired_unpaid(10, 10).expect("due").is_empty());
    }
}
