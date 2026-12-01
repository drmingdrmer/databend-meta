// Copyright 2021 Datafuse Labs
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Rejects client requests that write the keys reserved for cascade links.
//!
//! Only the server writes and deletes keys under [`CASCADE_PREFIX`]. The gRPC
//! service checks a write request before it is proposed, so a rejected request
//! never enters the raft log. Reads are not checked.

use anyerror::AnyError;
use databend_meta_base::cascade::CASCADE_PREFIX;

use crate::InvalidArgument;
use crate::UpsertKV;
use crate::protobuf as pb;

/// Checks that a client request does not write the keys reserved for cascade links.
pub trait CheckCascade {
    /// Returns an error if this request writes or deletes a key under [`CASCADE_PREFIX`].
    fn check_cascade(&self) -> Result<(), InvalidArgument>;
}

impl CheckCascade for UpsertKV {
    fn check_cascade(&self) -> Result<(), InvalidArgument> {
        check_key("UpsertKV", &self.key)
    }
}

impl CheckCascade for pb::TxnOp {
    fn check_cascade(&self) -> Result<(), InvalidArgument> {
        let Some(request) = &self.request else {
            return Ok(());
        };

        match request {
            pb::txn_op::Request::Get(_) => Ok(()),
            pb::txn_op::Request::Put(p) => check_key("Put", &p.key),
            pb::txn_op::Request::Delete(d) => check_key("Delete", &d.key),
            pb::txn_op::Request::DeleteByPrefix(d) => check_delete_by_prefix(&d.prefix),
            pb::txn_op::Request::FetchIncreaseU64(f) => check_key("FetchIncreaseU64", &f.key),
            pb::txn_op::Request::PutSequential(p) => {
                // A generated key is `prefix` followed by digits and `_`,
                // so it is reserved only if `prefix` is.
                check_key("PutSequential prefix", &p.prefix)?;
                check_key("PutSequential sequence_key", &p.sequence_key)
            }
            pb::txn_op::Request::PutCascadeKey(p) => check_put_cascade_key(p),
            pb::txn_op::Request::EnableCascade(e) => check_enable_cascade(e),
        }
    }
}

fn check_enable_cascade(e: &pb::EnableCascade) -> Result<(), InvalidArgument> {
    let request = "EnableCascade";
    let owner = e
        .owner
        .as_ref()
        .ok_or_else(|| invalid(request, "owner is missing"))?;
    check_owner(request, owner)
}

fn check_put_cascade_key(p: &pb::PutCascadeKey) -> Result<(), InvalidArgument> {
    let request = "PutCascadeKey";
    let target = p
        .target
        .as_ref()
        .ok_or_else(|| invalid(request, "target is missing"))?;
    let owner = p
        .owner
        .as_ref()
        .ok_or_else(|| invalid(request, "owner is missing"))?;

    if target.key.is_empty() {
        return Err(invalid(request, "target key is empty"));
    }
    check_key("PutCascadeKey target", &target.key)?;
    check_owner(request, owner)?;

    if target.key == owner.key {
        let reason = format!("target and owner are the same key {:?}", target.key);
        return Err(invalid(request, &reason));
    }
    Ok(())
}

/// An owner must exist, so it must have a key and cannot be asked to be absent.
fn check_owner(request: &str, owner: &pb::KeyLookup) -> Result<(), InvalidArgument> {
    if owner.key.is_empty() {
        return Err(invalid(request, "owner key is empty"));
    }
    check_key(&format!("{request} owner"), &owner.key)?;

    if owner.match_seq == Some(0) {
        let reason = format!(
            "owner {:?} with match_seq=0 must not exist, but an owner must exist",
            owner.key
        );
        return Err(invalid(request, &reason));
    }
    Ok(())
}

impl CheckCascade for pb::TxnRequest {
    fn check_cascade(&self) -> Result<(), InvalidArgument> {
        let branch_ops = self.operations.iter().flat_map(|b| b.operations.iter());
        let ops = branch_ops
            .chain(self.if_then.iter())
            .chain(self.else_then.iter());
        for op in ops {
            op.check_cascade()?;
        }
        Ok(())
    }
}

impl CheckCascade for pb::KvTransactionRequest {
    fn check_cascade(&self) -> Result<(), InvalidArgument> {
        let ops = self.branches.iter().flat_map(|b| b.operations.iter());
        for op in ops {
            op.check_cascade()?;
        }
        Ok(())
    }
}

/// Rejects a write or a delete of a key under [`CASCADE_PREFIX`].
fn check_key(request: &str, key: &str) -> Result<(), InvalidArgument> {
    if !key.starts_with(CASCADE_PREFIX) {
        return Ok(());
    }
    Err(reserved(format!("{request} {key:?}")))
}

/// Rejects a DeleteByPrefix that can delete a key under [`CASCADE_PREFIX`]:
/// its `prefix` starts with [`CASCADE_PREFIX`], or is a prefix of it, such as `__fd_`.
fn check_delete_by_prefix(prefix: &str) -> Result<(), InvalidArgument> {
    let inside = prefix.starts_with(CASCADE_PREFIX);
    let covers = CASCADE_PREFIX.starts_with(prefix);
    if !inside && !covers {
        return Ok(());
    }
    Err(reserved(format!("DeleteByPrefix {prefix:?}")))
}

/// Builds the error for a client request that writes keys under [`CASCADE_PREFIX`].
fn reserved(request: String) -> InvalidArgument {
    let reason = format!("keys under {CASCADE_PREFIX} are reserved for cascade links");
    let source = AnyError::error(reason);
    InvalidArgument::new(source, request)
}

fn invalid(request: &str, reason: &str) -> InvalidArgument {
    let source = AnyError::error(reason);
    InvalidArgument::new(source, request)
}

#[cfg(test)]
mod tests {
    use super::CheckCascade;
    use crate::TxnOp;
    use crate::TxnRequest;
    use crate::UpsertKV;
    use crate::protobuf as pb;

    fn b(s: &str) -> Vec<u8> {
        s.as_bytes().to_vec()
    }

    /// The message of the error that `check_cascade()` returns for `request`.
    fn reserved(request: &str) -> String {
        format!(
            "InvalidArgument: {request} source: keys under __fd_cascade/ are reserved for cascade links"
        )
    }

    #[test]
    fn test_cascade_check_upsert_kv() {
        let cases = [
            (UpsertKV::update("a/b", b"v"), Ok(())),
            (UpsertKV::delete("a/b"), Ok(())),
            (UpsertKV::update("__fd_cascade", b"v"), Ok(())),
            (
                UpsertKV::update("__fd_cascade/1/a", b"v"),
                Err(reserved(r#"UpsertKV "__fd_cascade/1/a""#)),
            ),
            (
                UpsertKV::delete("__fd_cascade/1/a"),
                Err(reserved(r#"UpsertKV "__fd_cascade/1/a""#)),
            ),
        ];

        for (upsert, want) in cases {
            let got = upsert.check_cascade().map_err(|e| e.to_string());
            assert_eq!(got, want, "upsert: {upsert:?}");
        }
    }

    #[test]
    fn test_cascade_check_txn_op() {
        let cases = [
            (TxnOp { request: None }, Ok(())),
            (TxnOp::get("__fd_cascade/1/a"), Ok(())),
            (TxnOp::put("a/b", b("v")), Ok(())),
            (
                TxnOp::put("__fd_cascade/1/a", b("v")),
                Err(reserved(r#"Put "__fd_cascade/1/a""#)),
            ),
            (TxnOp::delete("a/b"), Ok(())),
            (
                TxnOp::delete("__fd_cascade/1/a"),
                Err(reserved(r#"Delete "__fd_cascade/1/a""#)),
            ),
            (TxnOp::fetch_add_u64("a/b", 1), Ok(())),
            (
                TxnOp::fetch_add_u64("__fd_cascade/1/a", 1),
                Err(reserved(r#"FetchIncreaseU64 "__fd_cascade/1/a""#)),
            ),
        ];

        for (op, want) in cases {
            let got = op.check_cascade().map_err(|e| e.to_string());
            assert_eq!(got, want, "op: {op:?}");
        }
    }

    #[test]
    fn test_cascade_check_put_sequential() {
        let cases = [
            (TxnOp::put_sequential("log/", "seq", b("v")), Ok(())),
            // The generated keys `__fd_cascade000_...` are not under `__fd_cascade/`.
            (TxnOp::put_sequential("__fd_cascade", "seq", b("v")), Ok(())),
            (
                TxnOp::put_sequential("__fd_cascade/log/", "seq", b("v")),
                Err(reserved(r#"PutSequential prefix "__fd_cascade/log/""#)),
            ),
            (
                TxnOp::put_sequential("log/", "__fd_cascade/seq", b("v")),
                Err(reserved(r#"PutSequential sequence_key "__fd_cascade/seq""#)),
            ),
        ];

        for (op, want) in cases {
            let got = op.check_cascade().map_err(|e| e.to_string());
            assert_eq!(got, want, "op: {op:?}");
        }
    }

    /// The message of the error that `check_cascade()` returns for an invalid
    /// cascade op.
    fn invalid(request: &str, reason: &str) -> String {
        format!("InvalidArgument: {request} source: {reason}")
    }

    #[test]
    fn test_cascade_check_enable_cascade() {
        let enable = |owner: Option<pb::KeyLookup>| TxnOp {
            request: Some(pb::txn_op::Request::EnableCascade(pb::EnableCascade {
                owner,
            })),
        };

        let cases = [
            (TxnOp::enable_cascade("o"), Ok(())),
            (TxnOp::enable_cascade("o").match_seq(Some(3)), Ok(())),
            (
                enable(None),
                Err(invalid("EnableCascade", "owner is missing")),
            ),
            (
                TxnOp::enable_cascade(""),
                Err(invalid("EnableCascade", "owner key is empty")),
            ),
            (
                TxnOp::enable_cascade("__fd_cascade/1/o"),
                Err(reserved(r#"EnableCascade owner "__fd_cascade/1/o""#)),
            ),
            (
                TxnOp::enable_cascade("o").match_seq(Some(0)),
                Err(invalid(
                    "EnableCascade",
                    r#"owner "o" with match_seq=0 must not exist, but an owner must exist"#,
                )),
            ),
        ];

        for (op, want) in cases {
            let got = op.check_cascade().map_err(|e| e.to_string());
            assert_eq!(got, want, "op: {op:?}");
        }
    }

    #[test]
    fn test_cascade_check_put_cascade_key() {
        let put = |target: Option<pb::KeyLookup>, owner: Option<pb::KeyLookup>| TxnOp {
            request: Some(pb::txn_op::Request::PutCascadeKey(pb::PutCascadeKey {
                target,
                owner,
                ..pb::PutCascadeKey::default()
            })),
        };
        let put_key = |k: &str, o: &str| TxnOp::put_cascade_key(k, b("v"), o);

        let cases = [
            (put_key("a/b", "o"), Ok(())),
            (
                put_key("a/b", "o")
                    .match_seq(Some(0))
                    .match_owner_seq(Some(3)),
                Ok(()),
            ),
            (
                put(None, Some(pb::KeyLookup::just("o"))),
                Err(invalid("PutCascadeKey", "target is missing")),
            ),
            (
                put(Some(pb::KeyLookup::just("a/b")), None),
                Err(invalid("PutCascadeKey", "owner is missing")),
            ),
            (
                put_key("", "o"),
                Err(invalid("PutCascadeKey", "target key is empty")),
            ),
            (
                put_key("a/b", ""),
                Err(invalid("PutCascadeKey", "owner key is empty")),
            ),
            (
                put_key("__fd_cascade/1/a", "o"),
                Err(reserved(r#"PutCascadeKey target "__fd_cascade/1/a""#)),
            ),
            (
                put_key("a/b", "__fd_cascade/1/o"),
                Err(reserved(r#"PutCascadeKey owner "__fd_cascade/1/o""#)),
            ),
            (
                put_key("a/b", "a/b"),
                Err(invalid(
                    "PutCascadeKey",
                    r#"target and owner are the same key "a/b""#,
                )),
            ),
            (
                put_key("a/b", "o").match_owner_seq(Some(0)),
                Err(invalid(
                    "PutCascadeKey",
                    r#"owner "o" with match_seq=0 must not exist, but an owner must exist"#,
                )),
            ),
        ];

        for (op, want) in cases {
            let got = op.check_cascade().map_err(|e| e.to_string());
            assert_eq!(got, want, "op: {op:?}");
        }
    }

    #[test]
    fn test_cascade_check_delete_by_prefix() {
        let cases = [
            ("a/", Ok(())),
            ("__fd_cascadex", Ok(())),
            (
                "__fd_cascade/1/",
                Err(reserved(r#"DeleteByPrefix "__fd_cascade/1/""#)),
            ),
            (
                "__fd_cascade/",
                Err(reserved(r#"DeleteByPrefix "__fd_cascade/""#)),
            ),
            (
                "__fd_cascade",
                Err(reserved(r#"DeleteByPrefix "__fd_cascade""#)),
            ),
            ("__fd_", Err(reserved(r#"DeleteByPrefix "__fd_""#))),
            ("", Err(reserved(r#"DeleteByPrefix """#))),
        ];

        for (prefix, want) in cases {
            let op = TxnOp::delete_by_prefix(prefix);
            let got = op.check_cascade().map_err(|e| e.to_string());
            assert_eq!(got, want, "prefix: {prefix:?}");
        }
    }

    #[test]
    fn test_cascade_check_transactions() {
        let get = TxnOp::get("__fd_cascade/1/a");
        let put = TxnOp::put("a/b", b("v"));
        let reserved_put = TxnOp::put("__fd_cascade/1/a", b("v"));
        let rejected = Err(reserved(r#"Put "__fd_cascade/1/a""#));

        let txn = TxnRequest::new(vec![], vec![get.clone(), put.clone()]);
        let txn = txn.with_else(vec![put.clone()]);
        let txn = txn.push_branch(None, [get.clone(), put.clone()]);
        let got = txn.check_cascade().map_err(|e| e.to_string());
        assert_eq!(got, Ok(()));

        let txn = TxnRequest::default().push_branch(None, [put.clone(), reserved_put.clone()]);
        let got = txn.check_cascade().map_err(|e| e.to_string());
        assert_eq!(got, rejected);

        let txn = TxnRequest::new(vec![], vec![reserved_put.clone()]);
        let got = txn.check_cascade().map_err(|e| e.to_string());
        assert_eq!(got, rejected);

        let txn = TxnRequest::new(vec![], vec![]).with_else(vec![reserved_put.clone()]);
        let got = txn.check_cascade().map_err(|e| e.to_string());
        assert_eq!(got, rejected);

        let txn = pb::KvTransactionRequest {
            branches: vec![pb::ConditionalOperation::new(None, [get.clone(), put])],
        };
        let got = txn.check_cascade().map_err(|e| e.to_string());
        assert_eq!(got, Ok(()));

        let txn = pb::KvTransactionRequest {
            branches: vec![
                pb::ConditionalOperation::new(None, [get.clone()]),
                pb::ConditionalOperation::new(None, [get, reserved_put]),
            ],
        };
        let got = txn.check_cascade().map_err(|e| e.to_string());
        assert_eq!(got, rejected);
    }
}
