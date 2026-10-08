//! The switches `doctor` takes: what a warning does, and what it verifies
//! besides tables.

/// What a warning (duplicates on an ORDERPATH) does to `doctor`'s exit
/// code. Drift fails either way.
///
/// ```
/// use kevy_cli::doctor::OnWarning;
/// // `doctor --warn-is-failure`
/// assert_ne!(OnWarning::Fail, OnWarning::default());
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum OnWarning {
    /// Print the warning and still exit successfully.
    #[default]
    ///
    /// ```
    /// use kevy_cli::doctor::{OnWarning, run};
    /// # let port = include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/doc_server/serve.rs"));
    /// let mut client = kevy_resp_client::RespClient::connect("127.0.0.1", port)?;
    /// # client.request_borrowed(&[b"TABLE.DECLARE", b"users", b"PREFIX", b"user:", b"PK", b"id",
    /// #     b"COLUMN", b"id", b"i64", b"COLUMN", b"age", b"i64", b"INDEX", b"age", b"range"])?;
    /// # client.request_borrowed(&[b"HSET", b"user:1", b"id", b"1", b"age", b"30"])?;
    /// # client.request_borrowed(&[b"HSET", b"user:2", b"id", b"2", b"age", b"41"])?;
    /// client.request_borrowed(&[b"HSET", b"user:3", b"id", b"3", b"age", b"30"])?; // a second 30
    /// // the duplicate warns, and the cron still succeeds
    /// assert_eq!(run(&mut client, OnWarning::Report)?, std::process::ExitCode::SUCCESS);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    Report,
    /// Exit non-zero when anything warned (`--warn-is-failure`).
    ///
    /// ```
    /// use kevy_cli::doctor::{OnWarning, run};
    /// # let port = include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/doc_server/serve.rs"));
    /// let mut client = kevy_resp_client::RespClient::connect("127.0.0.1", port)?;
    /// # client.request_borrowed(&[b"TABLE.DECLARE", b"users", b"PREFIX", b"user:", b"PK", b"id",
    /// #     b"COLUMN", b"id", b"i64", b"COLUMN", b"age", b"i64", b"INDEX", b"age", b"range"])?;
    /// # client.request_borrowed(&[b"HSET", b"user:1", b"id", b"1", b"age", b"30"])?;
    /// # client.request_borrowed(&[b"HSET", b"user:2", b"id", b"2", b"age", b"41"])?;
    /// client.request_borrowed(&[b"HSET", b"user:3", b"id", b"3", b"age", b"30"])?; // a second 30
    /// assert_eq!(run(&mut client, OnWarning::Fail)?, std::process::ExitCode::FAILURE);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    Fail,
}

/// What `doctor` verifies besides tables. The default is tables only.
///
/// ```
/// use kevy_cli::doctor::Scope;
/// // `doctor --indexes --views`
/// let everything = Scope::default().with_indexes(true).with_views(true);
/// assert!(everything.indexes && everything.views);
/// assert!(!Scope::default().indexes);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub struct Scope {
    /// Indexes declared on their own (not compiled from a table).
    ///
    /// ```
    /// // `doctor --indexes`: an index `users.age` belongs to table `users`
    /// // and is verified with it; only an index no table compiled is added.
    /// let s = kevy_cli::doctor::Scope::default().with_indexes(true);
    /// assert!(s.indexes);
    /// ```
    pub indexes: bool,
    /// Views.
    ///
    /// ```
    /// // `doctor --views`: VIEW.VERIFY for every view VIEW.LIST names.
    /// let s = kevy_cli::doctor::Scope::default().with_views(true);
    /// assert!(s.views);
    /// ```
    pub views: bool,
}

impl Scope {
    /// Also verify indexes no table compiled (`--indexes`).
    ///
    /// ```
    /// let s = kevy_cli::doctor::Scope::default().with_indexes(true);
    /// assert!(s.indexes && !s.views);
    /// ```
    pub fn with_indexes(mut self, indexes: bool) -> Self {
        self.indexes = indexes;
        self
    }

    /// Also verify every view (`--views`).
    ///
    /// ```
    /// let s = kevy_cli::doctor::Scope::default().with_views(true);
    /// assert!(s.views && !s.indexes);
    /// ```
    pub fn with_views(mut self, views: bool) -> Self {
        self.views = views;
        self
    }
}
