use super::*;

use crate::config::RerankConfig;
use crate::synapse_embed::pause_test_support::with_fake_synapse_catalog;
use serde_json::json;
use std::net::TcpListener;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

fn endpoint() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    (listener, url)
}

fn never_connected(listener: &TcpListener) {
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn document_inference_on_device_embeds_only_through_the_engine_for_every_backend() {
    for backend in [
        SemanticBackend::Fastembed,
        SemanticBackend::OpenAiCompatible,
        SemanticBackend::Ollama,
        SemanticBackend::Synapse,
    ] {
        let (provider, url) = endpoint();
        let model = |id, purpose| {
            json!({
                "model":id,"task":"embed","fingerprint":id,"suited_for":[purpose],
                "recommended_batch":{"rows":8,"token_budget":3072}, "device_class":"cpu",
            })
        };
        let mut code = model("configured-code", "code");
        code["default_for_task"] = json!("embed");
        let mut text = model("text-example", "text");
        text["query_template"] = json!("Q:{text}");
        let list = json!({"table_epoch":2,"on_battery":true,"models":[code,text]});
        with_fake_synapse_catalog(
            list,
            Arc::new(AtomicU64::new(0)),
            0,
            |_| unreachable!(),
            |mut config, requests| {
                config.backend = backend;
                config.base_url = Some(url);
                config.model = "configured-code".into();
                let mut embedder = DocumentEmbedding::discover(&config).unwrap();
                assert!(embedder.waits_on_battery());
                assert_eq!(embedder.batch_size(), 8);
                assert_eq!(
                    embedder
                        .batch(config.documents, vec!["private passage".into()])
                        .unwrap(),
                    vec![Some(vec![1.0, 0.0])]
                );
                embedder
                    .query(
                        config.documents,
                        "a question",
                        QueryBudget::from_config(&config),
                    )
                    .unwrap();
                let calls = requests.lock().unwrap();
                assert_eq!(calls[1].1["params"]["model"], "text-example");
                assert_eq!(calls[1].1["params"]["items"][0]["text"], "private passage");
                assert_eq!(calls[2].1["params"]["text"], "Q:a question");
            },
        );
        never_connected(&provider);
    }
}

#[test]
fn document_inference_does_not_send_through_a_previous_provider_after_tightening() {
    let (provider, url) = endpoint();
    for backend in [SemanticBackend::OpenAiCompatible, SemanticBackend::Ollama] {
        let config = SemanticBackendConfig {
            backend,
            base_url: Some(url.clone()),
            documents: DocumentMeaning::Provider,
            ..SemanticBackendConfig::default()
        };
        let mut embedding = DocumentEmbedding::discover(&config).unwrap();
        for (mode, expected) in [
            (DocumentMeaning::OnDevice, Unavailable::Blocked),
            (DocumentMeaning::Off, Unavailable::Off),
        ] {
            assert_eq!(
                embedding.batch(mode, vec!["private passage".into()]),
                Err(expected)
            );
        }
    }
    let config = SemanticBackendConfig {
        documents: DocumentMeaning::Provider,
        ..SemanticBackendConfig::default()
    };
    let search = SearchConfig {
        rerank: Some(RerankConfig {
            backend: Some(RerankBackendKind::Remote),
            endpoint: Some(url),
            model: Some("ranker".into()),
            ..RerankConfig::default()
        }),
        ..SearchConfig::default()
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    let ranking = DocumentRanking::discover(&config, &search, deadline).unwrap();
    assert_eq!(
        ranking.score(
            DocumentMeaning::OnDevice,
            "question",
            &[RerankDoc {
                text: "private passage"
            }],
            deadline
        ),
        Err(Unavailable::Blocked)
    );
    assert!(
        DocumentRanking::discover(&SemanticBackendConfig::default(), &search, deadline).is_none()
    );
    never_connected(&provider);
}

#[test]
fn document_inference_on_device_ranks_only_through_the_text_engine_for_every_backend() {
    use crate::search_state::rerank::synapse::synapse_fixture::{config, fake_daemon};
    for backend in [
        RerankBackendKind::Off,
        RerankBackendKind::Remote,
        RerankBackendKind::Onnx,
        RerankBackendKind::Synapse,
    ] {
        let (provider, endpoint) = endpoint();
        let models = json!({"result":{"models":[
            {"task":"rerank", "model_id":"code-default", "default_for_task":"rerank", "fingerprint":"code"},
            {"task":"rerank", "model_id":"narrow-metal", "default_for_task":"rerank", "suited_for":["text"], "fingerprint":"narrow"},
            {"task":"rerank", "model_id":"chosen-text", "suited_for":["text"], "fingerprint":"text"},
        ]}});
        let catalog = json!({"result":{"models":[
            {"id":"narrow", "languages":["en"], "backends":[{"lane_id":"narrow-metal"}]},
        ]}});
        let (_dir, path, daemon) = fake_daemon(
            vec![
                Some(models),
                Some(catalog),
                Some(json!({"result":{"fingerprint":"text", "scores":[0.75]}})),
            ],
            true,
        );
        let search = SearchConfig {
            rerank: Some(RerankConfig {
                backend: Some(backend),
                endpoint: Some(endpoint),
                model: Some("code-default".into()),
                ..RerankConfig::default()
            }),
            ..SearchConfig::default()
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        let ranker = DocumentRanking::discover(&config(path), &search, deadline).unwrap();
        let docs = [RerankDoc {
            text: "passage not for a provider",
        }];
        assert_eq!(
            ranker.score(DocumentMeaning::OnDevice, "question", &docs, deadline),
            Ok(vec![0.75])
        );
        let requests = daemon.join().unwrap();
        assert_eq!(requests[1]["method"], "models.catalog");
        assert_eq!(requests[2]["params"]["model"], "chosen-text");
        assert_eq!(
            requests[2]["params"]["candidates"][0],
            "passage not for a provider"
        );
        never_connected(&provider);
    }
}
