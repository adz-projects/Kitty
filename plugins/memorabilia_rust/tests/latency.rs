//! Timing of recall's vector queries on a copy of a real store
//! (`MEMORABILIA_LATENCY_DB`, a `memorabilia.db` copy; it is only read).
//! Ignored by default: `cargo test --release --test latency -- --ignored --nocapture`.

use std::time::Instant;

use memorabilia::store::Db;

const EG1: &str = "litert:embeddinggemma-300M_seq256_mixed-precision";
const EG2: &str = "litert:embeddinggemma-2-text-270m";

fn query_vec() -> Vec<u8> {
    let v: Vec<f32> = (0..768)
        .map(|i| ((i * 37 % 101) as f32 - 50.0) / 50.0)
        .collect();
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

async fn time<T>(label: &str, f: impl std::future::Future<Output = T>) -> T {
    let t = Instant::now();
    let out = f.await;
    println!("{label:<48} {:>7.1} ms", t.elapsed().as_secs_f64() * 1000.0);
    out
}

#[tokio::test]
#[ignore]
async fn vector_query_latency() {
    let Ok(path) = std::env::var("MEMORABILIA_LATENCY_DB") else {
        eprintln!("set MEMORABILIA_LATENCY_DB; skipping");
        return;
    };
    let db = Db::open(&path).await.expect("open");
    let pool = db.pool();
    let q = query_vec();
    for round in 0..2 {
        println!("--- round {round}");
        let n: i64 = time(
            "count chunks in space (JOIN)",
            sqlx::query_scalar(
                "SELECT COUNT(*) FROM chunks_vec AS cv JOIN chunks AS c ON c.chunk_id = cv.chunk_id \
                 WHERE c.status = 'active' AND c.embedding_model = ?",
            )
            .bind(EG1)
            .fetch_one(pool),
        )
        .await
        .unwrap();
        println!("  = {n}");
        let _: i64 = time(
            "count chunks in space (no vec0)",
            sqlx::query_scalar(
                "SELECT COUNT(*) FROM chunks WHERE status = 'active' AND embedding_model = ?",
            )
            .bind(EG1)
            .fetch_one(pool),
        )
        .await
        .unwrap();
        let rows: Vec<(String, f64)> = time(
            "chunk search (JOIN, current)",
            sqlx::query_as(
                "SELECT chunk_id, dist FROM (SELECT cv.chunk_id AS chunk_id, \
                 vec_distance_cosine(cv.embedding, ?) AS dist FROM chunks_vec AS cv \
                 JOIN chunks AS c ON c.chunk_id = cv.chunk_id \
                 WHERE c.status = 'active' AND c.embedding_model = ?) \
                 WHERE dist IS NOT NULL ORDER BY dist ASC, chunk_id ASC LIMIT 16",
            )
            .bind(&q)
            .bind(EG1)
            .fetch_all(pool),
        )
        .await
        .unwrap();
        let _: Vec<(String, f64)> = time(
            "chunk search (CROSS JOIN, vec0 first)",
            sqlx::query_as(
                "SELECT chunk_id, dist FROM (SELECT cv.chunk_id AS chunk_id, \
                 vec_distance_cosine(cv.embedding, ?) AS dist FROM chunks_vec AS cv \
                 CROSS JOIN chunks AS c ON c.chunk_id = cv.chunk_id \
                 WHERE c.status = 'active' AND c.embedding_model = ?) \
                 WHERE dist IS NOT NULL ORDER BY dist ASC, chunk_id ASC LIMIT 16",
            )
            .bind(&q)
            .bind(EG1)
            .fetch_all(pool),
        )
        .await
        .unwrap();
        let _: Vec<(String, f64)> = time(
            "chunk search (vec0 alone, filter after)",
            sqlx::query_as(
                "SELECT cv.chunk_id, vec_distance_cosine(cv.embedding, ?) AS dist FROM chunks_vec AS cv \
                 ORDER BY dist ASC LIMIT 64",
            )
            .bind(&q)
            .fetch_all(pool),
        )
        .await
        .unwrap();
        let ids: Vec<String> = rows.iter().map(|r| r.0.clone()).collect();
        time("fetch_vectors (16 ids)", db.fetch_vectors(&ids))
            .await
            .unwrap();
        let _: i64 = time(
            "count claim vectors (JOIN)",
            sqlx::query_scalar(
                "SELECT COUNT(*) FROM claim_vectors v JOIN propositions p ON p.node_id = v.node_id \
                 WHERE v.embedding_model = ? AND p.status = 'active'",
            )
            .bind(EG2)
            .fetch_one(pool),
        )
        .await
        .unwrap();
        let claims: Vec<(String, f64, Vec<u8>)> = time(
            "nearest claims (current)",
            sqlx::query_as(
                "SELECT node_id, dist, embedding FROM (SELECT v.node_id AS node_id, \
                 vec_distance_cosine(v.embedding, ?) AS dist, v.embedding AS embedding \
                 FROM claim_vectors v JOIN propositions p ON p.node_id = v.node_id \
                 WHERE v.embedding_model = ? AND p.status = 'active' AND length(v.embedding) = ?) \
                 WHERE dist IS NOT NULL ORDER BY dist ASC, node_id ASC LIMIT 16",
            )
            .bind(&q)
            .bind(EG2)
            .bind(768 * 4)
            .fetch_all(pool),
        )
        .await
        .unwrap();
        println!("  claims returned {}", claims.len());
        let _: Vec<(String, f64)> = time(
            "nearest claims (no embedding column)",
            sqlx::query_as(
                "SELECT v.node_id, vec_distance_cosine(v.embedding, ?) AS dist \
                 FROM claim_vectors v CROSS JOIN propositions p ON p.node_id = v.node_id \
                 WHERE v.embedding_model = ? AND p.status = 'active' AND length(v.embedding) = ? \
                 ORDER BY dist ASC LIMIT 16",
            )
            .bind(&q)
            .bind(EG2)
            .bind(768 * 4)
            .fetch_all(pool),
        )
        .await
        .unwrap();
    }
}
