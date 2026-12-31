use super::*;
use serde_json::Value;

fn read(reply: &Value) -> Result<Answer, Refusal<'static>> {
    decode_answer(reply.to_string().as_bytes())
}

#[test]
fn recorded_program_input_use() {
    let records: Vec<Value> = serde_json::from_str(include_str!(
        "../../tests/fixtures/secret/program-input-v1/use.json"
    ))
    .unwrap();
    assert_eq!(records.len(), 2);
    for (record, mode) in records.iter().zip(["forwarded", "fleet"]) {
        assert_eq!(record["mode"], mode);
        let pending = &record["pending"];
        match (mode, read(pending).unwrap()) {
            ("forwarded", Answer::ApprovalRequired(approval)) => {
                assert_eq!(approval.request_id, "01HF7YAT000000000000000100");
                assert_eq!(approval.expires_at_ms, 601000);
                assert_eq!(
                    approval.statement_b64url,
                    pending["statement_b64url"].as_str().unwrap()
                );
            }
            ("fleet", Answer::CardFiled(card)) => {
                assert_eq!(
                    card.request_id.as_deref(),
                    Some("01HF7YAT000000000000000100")
                );
                assert_eq!(card.expires_at_ms, Some(601000));
            }
            (_, answer) => panic!("unexpected {mode} approval reply: {answer:?}"),
        }
        assert!(matches!(
            read(&record["without_reader"]),
            Err(Refusal::SecretApprovalUnavailable)
        ));
        assert!(matches!(
            read(&record["release"]),
            Ok(Answer::Granted(Grant::ProgramInput(value))) if value.expose() == b"fixture-service-key"
        ));
        for key in ["cancel_open", "cancel_unused_yes"] {
            assert_eq!(
                CancelAnswer::decode(record[key]["reply"].to_string().as_bytes()),
                CancelAnswer::Cancelled
            );
        }
        assert_eq!(
            CancelAnswer::decode(record["repeat_cancel_open"].to_string().as_bytes()),
            CancelAnswer::NotOpen
        );
        assert!(matches!(
            read(&record["use_after_cancel"]),
            Ok(Answer::ProgramInputRefused(Reason::StartUsed))
        ));
    }
}

#[test]
fn recorded_program_input_refusals() {
    let records: Value = serde_json::from_str(include_str!(
        "../../tests/fixtures/secret/program-input-v1/refusals.json"
    ))
    .unwrap();
    assert_eq!(
        read(&records["use_transport_error"]).unwrap_err(),
        invalid()
    );

    let use_result = records["use_result"].as_object().unwrap();
    let unasked = || {
        Reason::Other(Refusal::nothing(
            Program::Door,
            NothingGiven::VaultRefusedUnasked,
        ))
    };
    let expected = [
        ("wrong_caller", unasked()),
        ("unsupported_platform", unasked()),
        ("home_elsewhere", unasked()),
        ("remote_setup_incomplete", unasked()),
        ("no_fonso", Reason::NoPassword),
        ("card_limit", Reason::TooLong),
        ("unknown_name", Reason::NoPassword),
        ("missing_machine_id", unasked()),
        ("start_used", Reason::StartUsed),
        ("stale", Reason::Stale),
        ("not_listed", Reason::NotListed),
        ("changed", Reason::Changed),
        ("value_unusable", Reason::Unusable),
        ("pending_limit", Reason::TooManyOpen),
        ("declined", Reason::Declined),
        (
            "store_error",
            Reason::Other(Refusal::SecretApprovalUnavailable),
        ),
    ];
    assert_eq!(use_result.len(), expected.len() + 1);
    for (key, reason) in expected {
        assert!(
            matches!(read(&use_result[key]), Ok(Answer::ProgramInputRefused(actual)) if actual == reason),
            "{key}"
        );
    }
    assert!(matches!(
        read(&use_result["switch_off"]),
        Ok(Answer::LocalProgramsDisabled)
    ));

    let files = records["file_refusals"].as_object().unwrap();
    assert_eq!(files.len(), 14);
    for (key, reply) in files {
        let expected = match key.as_str() {
            "script" => "script",
            "shell" => "shell",
            "interpreter" => "interpreter",
            "runs_programs" => "runs_programs",
            "passes_input_on" => "passes_input_on",
            "raises_rights" => "raises_rights",
            _ => "not_a_program",
        };
        assert!(
            matches!(read(reply), Ok(Answer::ProgramInputRefused(Reason::Refused(actual))) if actual == expected),
            "{key}"
        );
    }
}
