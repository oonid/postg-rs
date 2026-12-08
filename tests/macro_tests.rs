

#[postg::test]
async fn test_url_injection(url: String) {
    assert!(url.starts_with("postgresql://"));
    assert!(!url.is_empty());
}

#[postg::test]
async fn test_db_injection(db: postg::engine::Postg) {
    assert!(db.port() > 0);
    assert!(db.connection_string().starts_with("postgresql://"));
}

#[postg::test]
async fn test_no_params() {
    let x = 1 + 1;
    assert_eq!(x, 2);
}

#[postg::test(engine = "postgresql-spock")]
async fn test_spock_config(db: postg::engine::Postg) {
    // Should successfully start the spock engine variant
    assert!(db.port() > 0);
}

#[postg::test(pg_version = 18)]
async fn test_pg_version_attribute(db: postg::engine::Postg) {
    assert_eq!(db.pg_major(), 18);
    let pool = sqlx::PgPool::connect(&db.connection_string()).await.unwrap();
    let version: String = sqlx::query_scalar("SHOW server_version").fetch_one(&pool).await.unwrap();
    assert!(version.starts_with("18."), "{version}");
}

#[postg::test(engine = "postgresql-pgvector", pg_version = 19)]
async fn test_engine_and_pg_version_attributes(db: postg::engine::Postg) {
    assert_eq!(db.pg_major(), 19);
    assert_eq!(db.config().engine, postg::config::Engine::PostgresqlPgvector);
}
