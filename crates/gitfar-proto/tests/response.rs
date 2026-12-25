use gitfar_proto::*;
use serde_json::json;

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

#[test]
fn untruncated_response_omits_reason_and_cursor() {
    let r: LogResponse = Response {
        text: "abc\n".into(),
        resolved_commit: SHA.into(),
        truncated: false,
        truncated_reason: None,
        next: None,
        meta: NoMeta {},
    };
    assert_eq!(
        serde_json::to_value(&r).unwrap(),
        json!({ "text": "abc\n", "resolved_commit": SHA, "truncated": false })
    );
}

#[test]
fn truncated_response_flattens_primitive_metadata() {
    let r: GrepResponse = Response {
        text: "a.rs:1:x\n".into(),
        resolved_commit: SHA.into(),
        truncated: true,
        truncated_reason: Some(TruncatedReason::Deadline),
        next: Some("CURSOR".into()),
        meta: GrepMeta {
            skipped_large: vec!["big.bin".into()],
        },
    };
    let v = serde_json::to_value(&r).unwrap();
    assert_eq!(
        v,
        json!({
            "text": "a.rs:1:x\n", "resolved_commit": SHA, "truncated": true,
            "truncated_reason": "deadline", "next": "CURSOR", "skipped_large": ["big.bin"]
        })
    );
    assert_eq!(serde_json::from_value::<GrepResponse>(v).unwrap(), r);
}

#[test]
fn binary_read_reports_binary_and_size() {
    let r: ReadResponse = Response {
        text: String::new(),
        resolved_commit: SHA.into(),
        truncated: false,
        truncated_reason: None,
        next: None,
        meta: ReadMeta {
            total_lines: None,
            binary: true,
            size: Some(42),
        },
    };
    let v = serde_json::to_value(&r).unwrap();
    assert_eq!(v["binary"], json!(true));
    assert_eq!(v["size"], json!(42));
    assert!(v.get("total_lines").is_none());
}

#[test]
fn text_read_reports_total_lines_without_binary_flag() {
    let v = serde_json::to_value(ReadMeta {
        total_lines: Some(7),
        binary: false,
        size: None,
    })
    .unwrap();
    assert_eq!(v, json!({ "total_lines": 7 }));
}

#[test]
fn primitive_response_serializes_like_its_inner_response_and_exposes_fields() {
    macro_rules! check {
        ($variant:ident, $ty:ty, $meta:expr) => {{
            let r: $ty = Response {
                text: "body\n".into(),
                resolved_commit: SHA.into(),
                truncated: true,
                truncated_reason: Some(TruncatedReason::Limit),
                next: Some("CURSOR".into()),
                meta: $meta,
            };
            let wrapped = PrimitiveResponse::$variant(r.clone());
            assert_eq!(
                serde_json::to_value(&wrapped).unwrap(),
                serde_json::to_value(&r).unwrap()
            );
            assert_eq!(wrapped.text(), "body\n");
            assert_eq!(wrapped.resolved_commit(), SHA);
            assert!(wrapped.truncated());
            assert_eq!(wrapped.truncated_reason(), Some(TruncatedReason::Limit));
            assert_eq!(wrapped.next(), Some("CURSOR"));
        }};
    }
    check!(Read, ReadResponse, ReadMeta::default());
    check!(Grep, GrepResponse, GrepMeta::default());
    check!(List, ListResponse, NoMeta {});
    check!(Log, LogResponse, NoMeta {});
    check!(Show, ShowResponse, NoMeta {});
    check!(Blame, BlameResponse, NoMeta {});
}

#[test]
fn untruncated_primitive_response_reports_no_reason_or_cursor() {
    let r: ShowResponse = Response {
        text: "abc\n".into(),
        resolved_commit: SHA.into(),
        truncated: false,
        truncated_reason: None,
        next: None,
        meta: NoMeta {},
    };
    let wrapped = PrimitiveResponse::Show(r);
    assert!(!wrapped.truncated());
    assert_eq!(wrapped.truncated_reason(), None);
    assert_eq!(wrapped.next(), None);
}
