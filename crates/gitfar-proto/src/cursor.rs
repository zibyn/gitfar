//! 续读游标: `base64url(version byte ‖ JSON {primitive, params, resolved_commit, offset})`
//! (spec §2.4, ADR 0004). Unsigned and stateless; the server re-authorizes every resume.

use crate::*;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};

const VERSION: u8 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cursor {
    /// Full 40-hex SHA; resumes skip rev resolution and run on it directly.
    pub resolved_commit: String,
    pub resume: Resume,
}

/// Original params plus the primitive's own offset; pairing them per variant keeps
/// a grep offset from ever riding on a log request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "primitive", rename_all = "snake_case", deny_unknown_fields)]
pub enum Resume {
    /// 1-based line to emit next.
    Read { params: ReadParams, next_line: u32 },
    /// Last emitted (path, line); resume strictly after it in path-then-line order.
    Grep {
        params: GrepParams,
        path: String,
        line: u32,
    },
    /// Entries already emitted.
    List { params: ListParams, skipped: u64 },
    /// Commits already emitted.
    Log { params: LogParams, skipped: u64 },
    /// Bytes of output text already emitted.
    Show {
        params: ShowParams,
        byte_offset: u64,
    },
    /// 1-based line to emit next.
    Blame { params: BlameParams, next_line: u32 },
}

impl ReadParams {
    /// 1-based starting line, defaulting to line 1.
    pub fn start_line_or_default(&self) -> u32 {
        self.start_line.unwrap_or(1)
    }
}

impl Resume {
    /// Fresh `read` starting at `start_line` (or line 1).
    pub fn read(params: ReadParams) -> Self {
        Self::Read {
            next_line: params.start_line_or_default(),
            params,
        }
    }

    /// Fresh `grep` before any match has been emitted.
    pub fn grep(params: GrepParams) -> Self {
        Self::Grep {
            params,
            path: String::new(),
            line: 0,
        }
    }

    /// Fresh `list` with no entries emitted yet.
    pub fn list(params: ListParams) -> Self {
        Self::List { params, skipped: 0 }
    }

    /// Fresh `log` with no commits emitted yet.
    pub fn log(params: LogParams) -> Self {
        Self::Log { params, skipped: 0 }
    }

    /// Fresh `show` from the first byte.
    pub fn show(params: ShowParams) -> Self {
        Self::Show {
            params,
            byte_offset: 0,
        }
    }

    /// Fresh `blame` starting at `start_line`.
    pub fn blame(params: BlameParams) -> Self {
        Self::Blame {
            next_line: params.start_line,
            params,
        }
    }

    pub fn primitive(&self) -> Primitive {
        match self {
            Self::Read { .. } => Primitive::Read,
            Self::Grep { .. } => Primitive::Grep,
            Self::List { .. } => Primitive::List,
            Self::Log { .. } => Primitive::Log,
            Self::Show { .. } => Primitive::Show,
            Self::Blame { .. } => Primitive::Blame,
        }
    }

    /// `(repo, rev)` this request targets.
    pub fn target(&self) -> (&str, Option<&str>) {
        match self {
            Self::Read { params: p, .. } => (&p.repo, p.rev.as_deref()),
            Self::Grep { params: p, .. } => (&p.repo, p.rev.as_deref()),
            Self::List { params: p, .. } => (&p.repo, p.rev.as_deref()),
            Self::Log { params: p, .. } => (&p.repo, p.rev.as_deref()),
            Self::Show { params: p, .. } => (&p.repo, Some(&p.rev)),
            Self::Blame { params: p, .. } => (&p.repo, p.rev.as_deref()),
        }
    }
}

/// A primitive request body: either fresh params or exactly `{"cursor": "…"}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    Fresh(Resume),
    Resume(Cursor),
}

impl Request {
    /// Parses the body sent to `primitive` (HTTP JSON body / MCP tool arguments).
    /// Every failure is `invalid_argument`.
    pub fn parse(primitive: Primitive, body: serde_json::Value) -> Result<Self, ErrorBody> {
        let invalid = |why: String| ErrorBody::new(ErrorCode::InvalidArgument, why);
        if let Some(encoded) = body.get("cursor") {
            if body.as_object().is_some_and(|o| o.len() != 1) {
                return Err(invalid("cursor must be sent alone".into()));
            }
            let encoded = encoded
                .as_str()
                .ok_or_else(|| invalid("cursor must be a string".into()))?;
            let cursor = Cursor::decode(encoded)?;
            if cursor.resume.primitive() != primitive {
                return Err(invalid(format!(
                    "cursor belongs to {}",
                    cursor.resume.primitive().name()
                )));
            }
            return Ok(Self::Resume(cursor));
        }
        fn from<P: serde::de::DeserializeOwned>(v: serde_json::Value) -> serde_json::Result<P> {
            serde_json::from_value(v)
        }
        let resume = match primitive {
            Primitive::Read => from(body).map(Resume::read),
            Primitive::Grep => from(body).map(Resume::grep),
            Primitive::List => from(body).map(Resume::list),
            Primitive::Log => from(body).map(Resume::log),
            Primitive::Show => from(body).map(Resume::show),
            Primitive::Blame => from(body).map(Resume::blame),
        };
        resume.map(Self::Fresh).map_err(|e| invalid(e.to_string()))
    }
}

impl Cursor {
    pub fn encode(&self) -> String {
        let mut bytes = vec![VERSION];
        serde_json::to_writer(&mut bytes, self).expect("cursor serializes");
        URL_SAFE_NO_PAD.encode(bytes)
    }

    /// Any failure is `invalid_argument`.
    pub fn decode(encoded: &str) -> Result<Self, ErrorBody> {
        let invalid = |why: &str| ErrorBody::new(ErrorCode::InvalidArgument, why);
        let bytes = URL_SAFE_NO_PAD
            .decode(encoded)
            .map_err(|_| invalid("cursor is not valid base64url"))?;
        let (&version, body) = bytes.split_first().ok_or_else(|| invalid("empty cursor"))?;
        if version != VERSION {
            return Err(invalid("unsupported cursor version"));
        }
        let cursor: Self = serde_json::from_slice(body).map_err(|_| invalid("malformed cursor"))?;
        // Trust boundary: the SHA reaches gix and the git CLI unresolved.
        let c = &cursor.resolved_commit;
        if c.len() != 40 || !c.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(invalid("malformed cursor"));
        }
        Ok(cursor)
    }
}
