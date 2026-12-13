use std::collections::BTreeMap;

use tracing::error;

/// `SELECT COUNT(*)` for a table. A query error logs and yields `0` rather than
/// failing the caller — used by the fail-soft metrics scrape where a single
/// broken series should never take the whole endpoint down.
///
/// `table` is expected to be a hard-coded literal at the call site, never user
/// input, so the format!-built query carries no injection surface.
pub(crate) async fn table_count(pool: &sqlx::SqlitePool, table: &str) -> u64 {
    let sql = format!("SELECT COUNT(*) FROM {table}");
    match sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql))
        .fetch_one(pool)
        .await
    {
        Ok(count) => count.max(0) as u64,
        Err(e) => {
            error!("query: counting {} failed: {}", table, e);
            0
        }
    }
}

/// `SELECT col, COUNT(*) ... GROUP BY col` as a label→count map. Same fail-soft
/// contract as [`table_count`]. `table`/`column` are expected to be hard-coded
/// literals at the call site.
pub(crate) async fn group_count(
    pool: &sqlx::SqlitePool,
    table: &str,
    column: &str,
) -> BTreeMap<String, u64> {
    let sql = format!("SELECT {column}, COUNT(*) FROM {table} GROUP BY {column}");
    match sqlx::query_as::<_, (String, i64)>(sqlx::AssertSqlSafe(sql))
        .fetch_all(pool)
        .await
    {
        Ok(rows) => rows
            .into_iter()
            .map(|(label, count)| (label, count.max(0) as u64))
            .collect(),
        Err(e) => {
            error!("query: grouping {}.{} failed: {}", table, column, e);
            BTreeMap::new()
        }
    }
}

/// The `WHERE` clause of a list query, built from typed filters.
///
/// Each filter is an `Option`: `None` puts no constraint on its column, and
/// `Some` keeps only the rows whose column holds one of the values, so
/// `Some(&[])` keeps none. A list query never widens because a filter came
/// out empty, as one built from a token's namespaces could.
///
/// Columns are `&'static str`: a literal of the code, never user input. Values
/// are bound, in the order of [`Conditions::values`].
#[derive(Debug, Default)]
pub(crate) struct Conditions {
    clauses: Vec<String>,
    values: Vec<String>,
}

impl Conditions {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Keep the rows whose `column` is one of `values`, unless `None`.
    pub(crate) fn any_of<T: ToString>(&mut self, column: &'static str, values: Option<&[T]>) {
        match values {
            None => {}
            Some([]) => self.clauses.push("0".to_string()),
            Some(values) => {
                let placeholders = vec!["?"; values.len()].join(", ");
                self.clauses.push(format!("{column} IN ({placeholders})"));
                self.values.extend(values.iter().map(ToString::to_string));
            }
        }
    }

    /// Leave out the rows whose `column` is one of `values`.
    pub(crate) fn none_of<T: ToString>(&mut self, column: &'static str, values: &[T]) {
        if values.is_empty() {
            return;
        }
        let placeholders = vec!["?"; values.len()].join(", ");
        self.clauses
            .push(format!("{column} NOT IN ({placeholders})"));
        self.values.extend(values.iter().map(ToString::to_string));
    }

    /// `base` followed by the clause, ` WHERE …` or nothing.
    pub(crate) fn apply(&self, base: &str) -> String {
        if self.clauses.is_empty() {
            base.to_string()
        } else {
            format!("{base} WHERE {}", self.clauses.join(" AND "))
        }
    }

    /// The values to bind, in order.
    pub(crate) fn values(&self) -> &[String] {
        &self.values
    }
}

#[cfg(test)]
mod tests {
    use super::Conditions;

    #[test]
    fn no_filter_is_no_clause() {
        let mut c = Conditions::new();
        c.any_of::<String>("namespace", None);
        assert_eq!(c.apply("SELECT * FROM t"), "SELECT * FROM t");
        assert!(c.values().is_empty());
    }

    #[test]
    fn filters_are_anded_and_values_bound_in_order() {
        let mut c = Conditions::new();
        c.any_of("namespace", Some(&["a", "b"][..]));
        c.any_of("status", Some(&["running"][..]));
        assert_eq!(
            c.apply("SELECT * FROM t"),
            "SELECT * FROM t WHERE namespace IN (?, ?) AND status IN (?)"
        );
        assert_eq!(c.values(), ["a", "b", "running"]);
    }

    #[test]
    fn none_of_leaves_values_out_and_nothing_when_empty() {
        let mut c = Conditions::new();
        c.none_of("status", &["deleted"]);
        c.none_of::<String>("kind", &[]);
        assert_eq!(
            c.apply("SELECT * FROM t"),
            "SELECT * FROM t WHERE status NOT IN (?)"
        );
        assert_eq!(c.values(), ["deleted"]);
    }

    #[test]
    fn an_empty_filter_keeps_no_row_rather_than_every_row() {
        let mut c = Conditions::new();
        c.any_of::<String>("namespace", Some(&[]));
        assert_eq!(c.apply("SELECT * FROM t"), "SELECT * FROM t WHERE 0");
    }

    #[tokio::test]
    async fn the_clause_runs_on_sqlite() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::query("CREATE TABLE t (namespace TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO t VALUES ('a'), ('b'), ('c')")
            .execute(&pool)
            .await
            .unwrap();

        let count = |c: Conditions| {
            let pool = pool.clone();
            async move {
                let sql = c.apply("SELECT COUNT(*) FROM t");
                let mut q = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql));
                for v in c.values() {
                    q = q.bind(v.clone());
                }
                q.fetch_one(&pool).await.unwrap()
            }
        };

        let mut some = Conditions::new();
        some.any_of("namespace", Some(&["a", "c"][..]));
        assert_eq!(count(some).await, 2);

        let mut none = Conditions::new();
        none.any_of::<String>("namespace", Some(&[]));
        assert_eq!(count(none).await, 0);

        assert_eq!(count(Conditions::new()).await, 3);
    }
}
