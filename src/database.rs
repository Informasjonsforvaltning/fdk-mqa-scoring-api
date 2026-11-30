use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use diesel::{
    expression_methods::ExpressionMethods,
    r2d2::{ConnectionManager, Pool, PooledConnection},
    result::{self, DatabaseErrorKind, Error as DieselError},
    sql_types::{Array, Text},
    Connection, PgConnection, QueryDsl, RunQueryDsl,
};
use uuid::Uuid;

use crate::{
    db_models::{
        DatasetAssessment, DimensionAggregateCountRow, DimensionAggregateRow, DimensionRow,
    },
    models, mqa_dimensions, schema,
};

/// Embedded database migrations for automatic schema management.
pub const MIGRATIONS: diesel_migrations::EmbeddedMigrations =
    diesel_migrations::embed_migrations!("./migrations");
type DB = diesel::pg::Pg;

/// Assessment graph serialization format stored for a dataset assessment.
pub enum AssessmentFormat {
    Turtle,
    JsonLd,
}

/// Runs all pending database migrations on the given connection.
fn run_migration(conn: &mut impl diesel_migrations::MigrationHarness<DB>) {
    conn.run_pending_migrations(MIGRATIONS).unwrap();
}

#[derive(thiserror::Error, Debug)]
pub enum DatabaseError {
    #[error("{0}: {1}")]
    ConfigError(&'static str, String),
    #[error(transparent)]
    R2d2Error(#[from] r2d2::Error),
    #[error(transparent)]
    DieselError(#[from] result::Error),
    #[error(transparent)]
    DieselConnectionError(#[from] diesel::ConnectionError),
    #[error(transparent)]
    DieselMigrationError(#[from] diesel_migrations::MigrationError),
    #[error(transparent)]
    SerdeError(#[from] serde_json::Error),
    #[error("empty json_score for dataset URI '{dataset_uri}'")]
    EmptyJsonScore { dataset_uri: String },
}

impl DatabaseError {
    /// Returns true if this error is a unique constraint violation on
    /// `dataset_assessments.dataset_uri` (same URI already stored with another id).
    pub fn is_duplicate_dataset_uri(&self) -> bool {
        matches!(
            self,
            DatabaseError::DieselError(DieselError::DatabaseError(
                DatabaseErrorKind::UniqueViolation,
                ref info,
            )) if info.constraint_name().as_deref() == Some("dataset_assessments_dataset_uri_key")
        )
    }
}

/// Retrieves an environment variable, returning a `DatabaseError` if not found.
fn var(key: &'static str) -> Result<String, DatabaseError> {
    std::env::var(key).map_err(|e| DatabaseError::ConfigError(key, e.to_string()))
}

/// Constructs a PostgreSQL connection URL from environment variables.
///
/// Required environment variables:
/// - `POSTGRES_HOST`: Database hostname
/// - `POSTGRES_PORT`: Database port number
/// - `POSTGRES_USERNAME`: Database username
/// - `POSTGRES_PASSWORD`: Database password
/// - `POSTGRES_DB_NAME`: Database name
fn database_url() -> Result<String, DatabaseError> {
    let host = var("POSTGRES_HOST")?;
    let port = var("POSTGRES_PORT")?
        .parse::<u16>()
        .map_err(|e| DatabaseError::ConfigError("POSTGRES_PORT", e.to_string()))?;
    let user = var("POSTGRES_USERNAME")?;
    let password = var("POSTGRES_PASSWORD")?;
    let dbname = var("POSTGRES_DB_NAME")?;
    let url = format!(
        "postgres://{user}:{password}@{host}:{port}/{dbname}\
         ?connect_timeout=10\
         &keepalives=1&keepalives_idle=30&keepalives_interval=10&keepalives_count=3\
         &tcp_user_timeout=60000"
    );

    Ok(url)
}

/// Runs all pending database migrations.
///
/// This function establishes a connection to the database and applies any
/// pending migrations defined in the `migrations/` directory.
pub fn migrate_database() -> Result<(), DatabaseError> {
    let url = database_url()?;
    let mut conn = PgConnection::establish(&url)?;
    run_migration(&mut conn);

    Ok(())
}

/// A connection pool for PostgreSQL database connections.
///
/// A single pool is created at startup and shared by all HTTP workers.
/// Connections are tested on checkout and recycled periodically.
#[derive(Clone)]
pub struct PgPool(Pool<ConnectionManager<PgConnection>>);

impl PgPool {
    /// Creates a new connection pool.
    ///
    /// The pool is configured with:
    /// - Maximum size: `POSTGRES_POOL_SIZE` (default 10)
    /// - Checkout timeout: 10s (fail fast instead of queueing requests for 30s)
    /// - Idle timeout 5 min / max lifetime 30 min (drop stale connections)
    /// - Test on checkout: enabled (validates connections before use)
    pub fn new() -> Result<Self, DatabaseError> {
        let url = database_url()?;
        let max_size = std::env::var("POSTGRES_POOL_SIZE")
            .ok()
            .map(|v| {
                v.parse::<u32>()
                    .map_err(|e| DatabaseError::ConfigError("POSTGRES_POOL_SIZE", e.to_string()))
            })
            .transpose()?
            .unwrap_or(10);
        let manager = ConnectionManager::new(url);
        let pool = Pool::builder()
            .max_size(max_size)
            .min_idle(Some(1))
            .connection_timeout(Duration::from_secs(10))
            .idle_timeout(Some(Duration::from_secs(5 * 60)))
            .max_lifetime(Some(Duration::from_secs(30 * 60)))
            .test_on_check_out(true)
            .build(manager)?;
        Ok(PgPool(pool))
    }

    /// Maximum number of connections in the pool.
    pub fn max_size(&self) -> u32 {
        self.0.max_size()
    }

    /// Gets a connection from the pool.
    ///
    /// Returns an error if no connections are available or if the pool is closed.
    pub fn get(&self) -> Result<PgConn, DatabaseError> {
        Ok(PgConn(self.0.get()?))
    }
}

/// A pooled PostgreSQL database connection.
///
/// This connection is automatically returned to the pool when dropped.
pub struct PgConn(PooledConnection<ConnectionManager<PgConnection>>);

impl PgConn {
    /// Tests the database connection by performing a lightweight query.
    ///
    /// This is used by the `/ready` endpoint to verify database connectivity.
    /// Uses a simple `SELECT 1` query which is the most efficient way to test
    /// a connection without touching any tables.
    pub fn test_connection(&mut self) -> Result<(), DatabaseError> {
        use diesel::deserialize::QueryableByName;
        use diesel::sql_query;
        use diesel::sql_types::Integer;

        #[derive(QueryableByName)]
        struct TestResult {
            #[diesel(sql_type = Integer)]
            #[diesel(column_name = "one")]
            _value: i32,
        }

        // Use a simple SELECT 1 query with an alias - this is the lightest possible query
        // and doesn't require any table access or counting
        let _: TestResult = sql_query("SELECT 1 AS one").get_result(&mut self.0)?;
        Ok(())
    }

    /// Stores or updates a dataset assessment in the database.
    ///
    /// If an assessment with the same ID already exists, it will be updated.
    /// Otherwise, a new assessment will be inserted.
    pub fn store_dataset_assessment(
        &mut self,
        assessment: DatasetAssessment,
    ) -> Result<(), DatabaseError> {
        use schema::dataset_assessments::dsl;

        diesel::insert_into(dsl::dataset_assessments)
            .values(&assessment)
            .on_conflict(dsl::id)
            .do_update()
            .set(&assessment)
            .execute(&mut self.0)?;

        Ok(())
    }

    /// Stores or updates a dimension score for a dataset.
    ///
    /// If a dimension with the same dataset URI and ID already exists, it will be updated.
    /// Otherwise, a new dimension will be inserted.
    pub fn store_dimension(&mut self, dimension: DimensionRow) -> Result<(), DatabaseError> {
        use schema::dimensions::dsl;

        diesel::insert_into(dsl::dimensions)
            .values(&dimension)
            .on_conflict((dsl::dataset_uri, dsl::id))
            .do_update()
            .set(&dimension)
            .execute(&mut self.0)?;

        Ok(())
    }

    /// Deletes all dimension records for a given dataset URI.
    ///
    /// This is typically called when updating a dataset assessment to remove
    /// old dimension data before inserting new values.
    pub fn drop_dataset_dimensions(&mut self, dataset_uri: &str) -> Result<(), DatabaseError> {
        use schema::dimensions::dsl;

        diesel::delete(dsl::dimensions)
            .filter(dsl::dataset_uri.eq(dataset_uri))
            .execute(&mut self.0)?;

        Ok(())
    }

    /// Retrieves an assessment graph for a given dataset assessment ID.
    ///
    /// Returns `None` if the assessment doesn't exist, or `Some(graph)` if found.
    pub fn assessment_graph(
        &mut self,
        dataset_assessment: Uuid,
        format: AssessmentFormat,
    ) -> Result<Option<String>, DatabaseError> {
        use schema::dataset_assessments::dsl;

        let id = dataset_assessment.to_string();
        let result = match format {
            AssessmentFormat::Turtle => dsl::dataset_assessments
                .filter(dsl::id.eq(&id))
                .select(dsl::turtle_assessment)
                .first(&mut self.0),
            AssessmentFormat::JsonLd => dsl::dataset_assessments
                .filter(dsl::id.eq(&id))
                .select(dsl::jsonld_assessment)
                .first(&mut self.0),
        };

        match result {
            Ok(assessment) => Ok(Some(assessment)),
            Err(result::Error::NotFound) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Retrieves JSON score data for multiple datasets.
    ///
    /// # Arguments
    ///
    /// * `dataset_uris` - A vector of dataset URIs to fetch scores for
    ///
    /// # Returns
    ///
    /// A HashMap mapping dataset URIs to their `DatasetScore` objects.
    ///
    /// URIs are filtered with Diesel `eq_any` (bound parameters).
    pub fn json_scores(
        &mut self,
        dataset_uris: &Vec<String>,
    ) -> Result<HashMap<String, models::DatasetScore>, DatabaseError> {
        use schema::dataset_assessments::dsl;

        let uris = dataset_uris
            .iter()
            .map(|uri| uri.to_string())
            .collect::<Vec<String>>();

        let rows: Vec<(String, String)> = dsl::dataset_assessments
            .filter(dsl::dataset_uri.eq_any(uris))
            .select((dsl::dataset_uri, dsl::json_score))
            .get_results(&mut self.0)?;

        let dataset_scores = rows
            .into_iter()
            .map(|(dataset_uri, json)| {
                if json.is_empty() {
                    tracing::error!(
                        dataset_uri = dataset_uri.as_str(),
                        "Empty JSON string found in database for dataset"
                    );
                    return Err(DatabaseError::EmptyJsonScore { dataset_uri });
                }
                serde_json::from_str(&json)
                    .map_err(|e| {
                        tracing::error!(
                            dataset_uri = dataset_uri.as_str(),
                            json_length = json.len(),
                            json_preview = if json.len() > 500 {
                                &json[..500]
                            } else {
                                &json
                            },
                            error = format!("{:?}", e).as_str(),
                            "Failed to parse JSON from database in json_scores"
                        );
                        DatabaseError::SerdeError(e)
                    })
                    .map(|score| (dataset_uri, score))
            })
            .collect::<Result<HashMap<String, models::DatasetScore>, DatabaseError>>()?;

        Ok(dataset_scores)
    }

    /// Calculates average dimension scores across multiple datasets.
    ///
    /// This function aggregates dimension scores (accessibility, findability, etc.)
    /// by computing the average score and max_score for each dimension type
    /// across all specified datasets.
    ///
    /// # Arguments
    ///
    /// * `dataset_uris` - A vector of dataset URIs to aggregate dimensions for
    ///
    /// # Returns
    ///
    /// A vector of `DimensionAggregate` objects, sorted by [`mqa_dimensions::DIMENSION_ORDER`].
    pub fn dimension_aggregates(
        &mut self,
        dataset_uris: &Vec<String>,
    ) -> Result<Vec<models::DimensionAggregate>, DatabaseError> {
        use diesel::sql_query;

        let aggregates: Vec<DimensionAggregateRow> = sql_query(
            "SELECT id, AVG(score)::float8 AS score, AVG(max_score)::float8 AS max_score \
             FROM dimensions WHERE dataset_uri = ANY($1) GROUP BY id",
        )
        .bind::<Array<Text>, _>(dataset_uris)
        .get_results(&mut self.0)?;

        let mut result: Vec<models::DimensionAggregate> = aggregates
            .into_iter()
            .map(
                |DimensionAggregateRow {
                     id,
                     score,
                     max_score,
                 }| models::DimensionAggregate {
                    id,
                    score,
                    max_score,
                },
            )
            .collect();

        sort_by_dimension_order(&mut result);

        Ok(result)
    }

    /// Aggregates dimension scores across datasets without loading per-dataset documents.
    ///
    /// Duplicate URIs are ignored. Returns the number of distinct scored datasets among
    /// `dataset_uris` together with the per-dimension averages, sorted by
    /// [`mqa_dimensions::DIMENSION_ORDER`]. The count is `0` when none of the URIs are scored.
    pub fn dimension_aggregates_with_count(
        &mut self,
        dataset_uris: &[String],
    ) -> Result<(i64, Vec<models::DimensionAggregate>), DatabaseError> {
        use diesel::sql_query;

        let uris: Vec<&str> = dataset_uris
            .iter()
            .map(String::as_str)
            .collect::<HashSet<&str>>()
            .into_iter()
            .collect();

        let rows: Vec<DimensionAggregateCountRow> = sql_query(
            "SELECT id, AVG(score)::float8 AS score, AVG(max_score)::float8 AS max_score, \
             COUNT(DISTINCT dataset_uri)::int8 AS datasets \
             FROM dimensions WHERE dataset_uri = ANY($1) GROUP BY id",
        )
        .bind::<Array<Text>, _>(uris)
        .get_results(&mut self.0)?;

        let count = rows.iter().map(|row| row.datasets).max().unwrap_or(0);

        let mut aggregations: Vec<models::DimensionAggregate> = rows
            .into_iter()
            .map(|row| models::DimensionAggregate {
                id: row.id,
                score: row.score,
                max_score: row.max_score,
            })
            .collect();

        sort_by_dimension_order(&mut aggregations);

        Ok((count, aggregations))
    }
}

/// Sorts aggregates by [`mqa_dimensions::DIMENSION_ORDER`]; unknown ids go last.
fn sort_by_dimension_order(aggregates: &mut [models::DimensionAggregate]) {
    let position = |id: &str| {
        mqa_dimensions::DIMENSION_ORDER
            .iter()
            .position(|&x| x == id)
            .unwrap_or(usize::MAX)
    };
    aggregates.sort_by_key(|a| position(&a.id));
}
