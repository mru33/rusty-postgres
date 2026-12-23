//! Explicit transaction helper with automatic rollback.

use std::ops::{Deref, DerefMut};

use crate::{Client, ClientError};

/// An open transaction borrowed from a [`Client`].
///
/// The transaction is rolled back on drop unless [`Transaction::commit`] or
/// [`Transaction::rollback`] has already finished it.
pub struct Transaction<'a> {
    client: &'a mut Client,
    finished: bool,
}

impl<'a> Transaction<'a> {
    fn begin(client: &'a mut Client) -> Result<Self, ClientError> {
        client.simple_query("BEGIN")?;
        Ok(Self {
            client,
            finished: false,
        })
    }

    /// Commits the transaction.
    pub fn commit(mut self) -> Result<(), ClientError> {
        let result = self.client.simple_query("COMMIT").map(|_| ());
        if result.is_ok() {
            self.finished = true;
        }
        result
    }

    /// Rolls the transaction back.
    pub fn rollback(mut self) -> Result<(), ClientError> {
        let result = self.client.simple_query("ROLLBACK").map(|_| ());
        self.finished = true;
        result
    }

    /// Creates a savepoint named `name`.
    pub fn savepoint(&mut self, name: &str) -> Result<(), ClientError> {
        self.run(&format!("SAVEPOINT {}", quote_identifier(name)))
    }

    /// Rolls back to the savepoint `name`.
    pub fn rollback_to(&mut self, name: &str) -> Result<(), ClientError> {
        self.run(&format!("ROLLBACK TO SAVEPOINT {}", quote_identifier(name)))
    }

    /// Releases the savepoint `name`.
    pub fn release(&mut self, name: &str) -> Result<(), ClientError> {
        self.run(&format!("RELEASE SAVEPOINT {}", quote_identifier(name)))
    }

    /// The underlying client, for running statements inside the transaction.
    pub fn client(&mut self) -> &mut Client {
        self.client
    }

    fn run(&mut self, sql: &str) -> Result<(), ClientError> {
        self.client.simple_query(sql).map(|_| ())
    }
}

impl Deref for Transaction<'_> {
    type Target = Client;

    fn deref(&self) -> &Self::Target {
        self.client
    }
}

impl DerefMut for Transaction<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.client
    }
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.client.simple_query("ROLLBACK");
            self.finished = true;
        }
    }
}

impl Client {
    /// Starts a transaction and returns a guard that rolls back on drop.
    pub fn transaction(&mut self) -> Result<Transaction<'_>, ClientError> {
        Transaction::begin(self)
    }

    /// Runs `body` in a transaction, committing on success and rolling back on
    /// error.
    pub fn with_transaction<T>(
        &mut self,
        body: impl FnOnce(&mut Transaction<'_>) -> Result<T, ClientError>,
    ) -> Result<T, ClientError> {
        let mut transaction = self.transaction()?;
        match body(&mut transaction) {
            Ok(value) => {
                transaction.commit()?;
                Ok(value)
            }
            Err(error) => {
                let _ = transaction.rollback();
                Err(error)
            }
        }
    }
}

fn quote_identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}
