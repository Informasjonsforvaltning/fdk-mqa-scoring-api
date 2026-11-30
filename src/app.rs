use actix_web::{
    body::{BoxBody, EitherBody},
    dev::{ServiceFactory, ServiceRequest, ServiceResponse},
    web, App,
};
use utoipa::openapi::OpenApi;
use utoipa_swagger_ui::SwaggerUi;

use crate::{
    cors::cors,
    database::PgPool,
    handlers::{
        assessments::{assessment_graph, assessments, update_assessment},
        health::{ping, ready},
        metrics::metrics,
        scores::{scores, scores_aggregate},
    },
    metrics::{register_metrics, HttpMetrics},
};

pub fn app(
    pool: PgPool,
) -> App<
    impl ServiceFactory<
        ServiceRequest,
        Response = ServiceResponse<EitherBody<BoxBody>>,
        Error = actix_web::Error,
        Config = (),
        InitError = (),
    >,
> {
    let openapi = serde_yaml::from_str::<OpenApi>(include_str!("../openapi.yaml")).unwrap();

    register_metrics();

    App::new()
        .wrap(cors())
        .wrap(HttpMetrics)
        .app_data(web::PayloadConfig::default().limit(50_000_000)) // 50 MB limit
        .app_data(web::Data::new(pool))
        .service(ping)
        .service(ready)
        .service(metrics)
        .service(assessment_graph)
        .service(update_assessment)
        .service(assessments)
        .service(scores)
        .service(scores_aggregate)
        .service(SwaggerUi::new("/swagger-ui/{_:.*}").url("/openapi.json", openapi.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::{
        http::{header::ContentType, header::HeaderValue, StatusCode},
        test::{self, TestRequest},
    };
    use dotenvy::from_filename;
    use serde_json::Value;
    use uuid::Uuid;

    use crate::database::migrate_database;

    const ASSESSMENT_ID: &str = "02f09a3f-1624-3b1d-8409-44eff7708208";
    const MISSING_ASSESSMENT_ID: &str = "02f09a3f-1624-3b1d-1337-44eff7708208";
    const CONFLICT_ASSESSMENT_ID: &str = "02f09a3f-1624-3b1d-9999-44eff7708208";
    const ORIGIN: &str = "http://localhost:8080";
    const VALID_API_KEY: &str = "foo";

    fn load_test_env() {
        if let Err(err) = from_filename(".env.test") {
            println!("Error loading .env.test: {err}");
        }
    }

    fn setup() {
        load_test_env();
        migrate_database().unwrap();
    }

    fn assessment_path(id: &str) -> String {
        format!("/api/assessments/{id}")
    }

    fn post_fixture() -> Value {
        serde_json::from_str(include_str!("../tests/post.json")).unwrap()
    }

    fn score_fixture() -> Value {
        serde_json::from_str(include_str!("../tests/score.json")).unwrap()
    }

    fn datasets_request(uri: &str) -> Value {
        serde_json::json!({ "datasets": [uri] })
    }

    fn store_assessment_request(id: &str) -> TestRequest {
        TestRequest::post()
            .insert_header(ContentType::json())
            .insert_header(("X-API-KEY", VALID_API_KEY))
            .insert_header(("Origin", ORIGIN))
            .set_json(post_fixture())
            .uri(&assessment_path(id))
    }

    #[actix_web::test]
    async fn test_ping() {
        setup();
        let app = test::init_service(app(PgPool::new().unwrap())).await;
        let req = TestRequest::get()
            .insert_header(ContentType::plaintext())
            .insert_header(("Origin", ORIGIN))
            .uri("/ping")
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(resp.status().is_success());
    }

    #[actix_web::test]
    async fn test_metrics() {
        setup();
        let app = test::init_service(app(PgPool::new().unwrap())).await;

        let ping_req = TestRequest::get()
            .insert_header(ContentType::plaintext())
            .insert_header(("Origin", ORIGIN))
            .uri("/ping")
            .to_request();
        let ping_resp = test::call_service(&app, ping_req).await;
        assert!(ping_resp.status().is_success());

        let req = TestRequest::get()
            .insert_header(ContentType::plaintext())
            .insert_header(("Origin", ORIGIN))
            .uri("/metrics")
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(resp.status().is_success());

        let body = String::from_utf8(test::read_body(resp).await.to_vec()).unwrap();
        assert!(body.contains("http_requests_total"));
        assert!(body.contains("http_request_duration_seconds"));
    }

    #[actix_web::test]
    async fn test_ready() {
        setup();
        let app = test::init_service(app(PgPool::new().unwrap())).await;
        let req = TestRequest::get()
            .insert_header(ContentType::plaintext())
            .insert_header(("Origin", ORIGIN))
            .uri("/ready")
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert!(resp.status().is_success());
    }

    #[actix_web::test]
    async fn test_404() {
        setup();
        let app = test::init_service(app(PgPool::new().unwrap())).await;

        let req = TestRequest::get()
            .insert_header(ContentType::plaintext())
            .insert_header(("Origin", ORIGIN))
            .uri(&assessment_path(MISSING_ASSESSMENT_ID))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[actix_web::test]
    async fn test_cors_allowed_origins() {
        setup();
        let app = test::init_service(app(PgPool::new().unwrap())).await;

        let origins = [
            "https://example.com",
            "https://api.example.com",
            "http://localhost:8080",
            "http://localhost:8081",
        ];

        for origin in &origins {
            let req = TestRequest::get()
                .insert_header(("Origin", *origin))
                .uri("/ready")
                .to_request();

            let resp = test::call_service(&app, req).await;

            assert_eq!(resp.status(), StatusCode::OK);
            assert!(resp.headers().contains_key("access-control-allow-origin"));

            let cors_header = resp.headers().get("access-control-allow-origin").unwrap();
            assert_eq!(cors_header, HeaderValue::from_str(origin).unwrap());
        }
    }

    #[actix_web::test]
    async fn test_cors_disallowed_origins() {
        setup();
        let app = test::init_service(app(PgPool::new().unwrap())).await;

        let req = TestRequest::get()
            .insert_header(("Origin", "https://exxxample.com"))
            .uri("/ready")
            .to_request();

        let resp = test::call_service(&app, req).await;

        assert_eq!(resp.status(), StatusCode::OK);
        assert!(!resp.headers().contains_key("access-control-allow-origin"));
    }

    #[actix_web::test]
    async fn test_assessments_not_implemented() {
        setup();
        let app = test::init_service(app(PgPool::new().unwrap())).await;

        let req = TestRequest::post()
            .insert_header(ContentType::json())
            .insert_header(("Origin", ORIGIN))
            .set_json(datasets_request("https://dataset.foo"))
            .uri("/api/assessments")
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), StatusCode::NOT_IMPLEMENTED);
    }

    #[actix_web::test]
    async fn rejects_missing_api_key() {
        setup();
        let app = test::init_service(app(PgPool::new().unwrap())).await;

        let req = TestRequest::post()
            .insert_header(ContentType::json())
            .insert_header(("Origin", ORIGIN))
            .set_json(post_fixture())
            .uri(&assessment_path(ASSESSMENT_ID))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[actix_web::test]
    async fn rejects_wrong_api_key() {
        setup();
        let app = test::init_service(app(PgPool::new().unwrap())).await;

        let req = TestRequest::post()
            .insert_header(ContentType::json())
            .insert_header(("X-API-KEY", "bar"))
            .insert_header(("Origin", ORIGIN))
            .set_json(post_fixture())
            .uri(&assessment_path(ASSESSMENT_ID))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[actix_web::test]
    async fn stores_assessment_and_returns_turtle() {
        setup();
        let app = test::init_service(app(PgPool::new().unwrap())).await;

        let resp =
            test::call_service(&app, store_assessment_request(ASSESSMENT_ID).to_request()).await;
        assert!(resp.status().is_success());

        let req = TestRequest::get()
            .insert_header(("Origin", ORIGIN))
            .uri(&assessment_path(ASSESSMENT_ID))
            .to_request();
        let bytes = test::call_and_read_body(&app, req).await;
        assert_eq!(
            String::from_utf8(bytes.to_vec()).unwrap(),
            include_str!("../tests/assessment.ttl")
        );
    }

    #[actix_web::test]
    async fn stores_assessment_and_returns_json_ld() {
        setup();
        let app = test::init_service(app(PgPool::new().unwrap())).await;

        let resp =
            test::call_service(&app, store_assessment_request(ASSESSMENT_ID).to_request()).await;
        assert!(resp.status().is_success());

        let expected =
            crate::rdf::turtle_to_jsonld(post_fixture()["turtle_assessment"].as_str().unwrap())
                .unwrap();

        let req = TestRequest::get()
            .insert_header(("Origin", ORIGIN))
            .insert_header(("Accept", "application/ld+json"))
            .uri(&assessment_path(ASSESSMENT_ID))
            .to_request();
        let bytes = test::call_and_read_body(&app, req).await;
        assert_eq!(String::from_utf8(bytes.to_vec()).unwrap(), expected);
    }

    #[actix_web::test]
    async fn returns_scores_for_dataset_uri() {
        setup();
        let app = test::init_service(app(PgPool::new().unwrap())).await;

        let resp =
            test::call_service(&app, store_assessment_request(ASSESSMENT_ID).to_request()).await;
        assert!(resp.status().is_success());

        let req = TestRequest::post()
            .insert_header(ContentType::json())
            .insert_header(("Origin", ORIGIN))
            .set_json(datasets_request("https://dataset.foo"))
            .uri("/api/scores")
            .to_request();
        let body: Value = test::call_and_read_body_json(&app, req).await;
        assert_eq!(body, score_fixture());
    }

    fn aggregate_request(body: Value) -> TestRequest {
        TestRequest::post()
            .insert_header(ContentType::json())
            .insert_header(("Origin", ORIGIN))
            .set_json(body)
            .uri("/api/scores/aggregate")
    }

    #[actix_web::test]
    async fn returns_aggregate_for_dataset_uris() {
        setup();
        let app = test::init_service(app(PgPool::new().unwrap())).await;

        let resp =
            test::call_service(&app, store_assessment_request(ASSESSMENT_ID).to_request()).await;
        assert!(resp.status().is_success());

        // Duplicates and unscored URIs must not affect the count or the averages.
        let req = aggregate_request(serde_json::json!({
            "datasets": ["https://dataset.foo", "https://dataset.foo", "https://dataset.unscored"]
        }))
        .to_request();
        let body: Value = test::call_and_read_body_json(&app, req).await;

        let expected_aggregations = score_fixture()["aggregations"].clone();
        let sum = |field: &str| -> f64 {
            expected_aggregations
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a[field].as_f64().unwrap())
                .sum()
        };

        assert_eq!(body["count"], 1);
        assert_eq!(body["aggregations"], expected_aggregations);
        assert_eq!(body["score"].as_f64().unwrap(), sum("score"));
        assert_eq!(body["max_score"].as_f64().unwrap(), sum("max_score"));
    }

    #[actix_web::test]
    async fn returns_empty_aggregate_for_unknown_dataset_uris() {
        setup();
        let app = test::init_service(app(PgPool::new().unwrap())).await;

        let req =
            aggregate_request(datasets_request("https://dataset.does-not-exist")).to_request();
        let body: Value = test::call_and_read_body_json(&app, req).await;

        assert_eq!(
            body,
            serde_json::json!({ "count": 0, "score": 0.0, "max_score": 0.0, "aggregations": [] })
        );
    }

    #[actix_web::test]
    async fn rejects_invalid_aggregate_request() {
        setup();
        let app = test::init_service(app(PgPool::new().unwrap())).await;

        let req = aggregate_request(serde_json::json!({ "foo": "bar" })).to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[actix_web::test]
    async fn rejects_duplicate_dataset_uri_with_different_id() {
        setup();
        let app = test::init_service(app(PgPool::new().unwrap())).await;

        // Keep fixture IDs valid so typos fail loudly.
        Uuid::parse_str(ASSESSMENT_ID).unwrap();
        Uuid::parse_str(CONFLICT_ASSESSMENT_ID).unwrap();

        let resp =
            test::call_service(&app, store_assessment_request(ASSESSMENT_ID).to_request()).await;
        assert!(resp.status().is_success());

        let resp = test::call_service(
            &app,
            store_assessment_request(CONFLICT_ASSESSMENT_ID).to_request(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CONFLICT);
    }
}
