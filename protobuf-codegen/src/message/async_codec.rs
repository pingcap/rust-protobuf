//! Only the listed RPC types participate. Keep dispatch static, including
//! inside oneofs, so unrelated messages need no async trait or boxed future.

use super::MessageGen;
use code_writer::CodeWriter;
use field::{FieldElem, FieldGen, FieldKind, RepeatedField};
use protobuf::descriptor::FieldDescriptorProto_Type::TYPE_BYTES;
use protobuf::descriptorx::WithScope;
use rust_types_values::{PrimitiveTypeVariant, RustType};

fn supports_async(name: &str) -> bool {
    matches!(
        name,
        ".coprocessor.Request"
            | ".coprocessor.Response"
            | ".coprocessor.StoreBatchTask"
            | ".coprocessor.StoreBatchTaskResponse"
            | ".kvrpcpb.BatchGetRequest"
            | ".kvrpcpb.BatchGetResponse"
            | ".kvrpcpb.CommitRequest"
            | ".kvrpcpb.GetResponse"
            | ".kvrpcpb.KvPair"
            | ".kvrpcpb.Mutation"
            | ".kvrpcpb.PessimisticLockRequest"
            | ".kvrpcpb.PessimisticLockResponse"
            | ".kvrpcpb.PrewriteRequest"
            | ".kvrpcpb.ResolveLockRequest"
            | ".kvrpcpb.ScanLockResponse"
            | ".kvrpcpb.ScanResponse"
            | ".tikvpb.BatchCommandsRequest"
            | ".tikvpb.BatchCommandsRequest.Request"
            | ".tikvpb.BatchCommandsResponse"
            | ".tikvpb.BatchCommandsResponse.Response"
    )
}

fn async_child(field: &FieldGen) -> bool {
    supports_async(field.proto_field.field.get_type_name())
}

fn chunk_bytes(field: &FieldGen) -> bool {
    matches!(
        field.elem(),
        FieldElem::Primitive(TYPE_BYTES, PrimitiveTypeVariant::Default)
    )
}

fn unpacked_repeated(field: &FieldGen) -> bool {
    matches!(
        field.kind,
        FieldKind::Repeated(RepeatedField { packed: false, .. })
    )
}

fn write_sync(w: &mut CodeWriter, write: impl Fn(&mut CodeWriter)) {
    w.block("output.write_sync(|os| {", "}).await?;", |w| {
        write(w);
        w.write_line("Ok(())");
    });
}

fn write_element(w: &mut CodeWriter, field: &FieldGen, ty: &RustType) {
    let number = field.proto_field.number();
    if async_child(field) {
        w.write_line(format!("output.write_message_async({}, v).await?;", number));
    } else if chunk_bytes(field) {
        w.write_line(format!("output.write_bytes_async({}, v).await?;", number));
    } else {
        write_sync(w, |w| field.write_write_element(w, "os", "v", ty));
    }
}

impl<'a> MessageGen<'a> {
    pub(super) fn write_async_codec(&self, w: &mut CodeWriter) {
        if !supports_async(&self.message.name_absolute()) {
            return;
        }
        w.write_line("");
        w.impl_for_block(
            "::protobuf::async_codec::AsyncMessage",
            &self.type_name,
            |w| {
                self.write_async_encode(w);
                self.write_async_decode(w);
            },
        );
    }

    fn write_async_encode(&self, w: &mut CodeWriter) {
        w.expr_block(
            "async fn write_to_with_cached_sizes_async<C: ::protobuf::async_codec::Checkpoint>(\
            &self, output: &mut ::protobuf::async_codec::AsyncCodedOutputStream<C>\
            ) -> ::protobuf::ProtobufResult<()>",
            |w| {
                for f in self.fields_except_oneof_and_group() {
                    if unpacked_repeated(f) {
                        f.write_for_self_field(w, "v", |w, ty| write_element(w, f, ty));
                    } else if chunk_bytes(f) {
                        w.if_stmt(format!("!self.{}.is_empty()", f.rust_name), |w| {
                            w.write_line(format!(
                                "output.write_bytes_async({}, &self.{}).await?;",
                                f.proto_field.number(), f.rust_name
                            ));
                        });
                    } else {
                        write_sync(w, |w| f.write_message_write_field(w));
                    }
                }
                self.write_match_each_oneof_variant(w, |w, variant, _, ty| {
                    write_element(w, &variant.field, ty);
                });
                w.write_line("output.write_sync(|os| os.write_unknown_fields(self.get_unknown_fields())).await");
            },
        );
    }

    fn write_async_decode(&self, w: &mut CodeWriter) {
        w.expr_block(
            "async fn merge_from_async<R: ::std::io::BufRead + Send, C: ::protobuf::async_codec::Checkpoint>(\
            &mut self, input: &mut ::protobuf::async_codec::AsyncCodedInputStream<R, C>\
            ) -> ::protobuf::ProtobufResult<()>",
            |w| {
                let deferred: Vec<_> = self.fields_except_group().into_iter()
                    .filter(|f| async_child(f) || chunk_bytes(f))
                    .collect();
                if deferred.is_empty() {
                    w.block(
                        "input.read_fields(|is, field_number, wire_type| {",
                        "}).await.map(|_| ())",
                        |w| self.write_read_fields(w),
                    );
                    return;
                }
                w.block(
                    "while let Some((number, len)) = input.read_fields(|is, field_number, wire_type| {",
                    "}).await? {",
                    |w| self.write_read_fields(w),
                );
                w.indented(|w| {
                    w.match_block("number", |w| {
                        for f in &deferred {
                            w.case_block(f.proto_field.number().to_string(), |w| resume_field(w, f));
                        }
                        w.case_block("_", |w| w.write_line("unreachable!()"));
                    });
                });
                w.write_line("}");
                w.write_line("Ok(())");
            },
        );
    }

    fn write_read_fields(&self, w: &mut CodeWriter) {
        w.match_block("field_number", |w| {
            for f in self.fields_except_group() {
                w.case_block(f.proto_field.number().to_string(), |w| {
                    if async_child(f) {
                        f.write_assert_wire_type("wire_type", w);
                        w.write_line("return Ok(Some(is.read_raw_varint64()?));");
                    } else if chunk_bytes(f) {
                        f.write_assert_wire_type("wire_type", w);
                        w.write_line(format!(
                            "return ::protobuf::async_codec::read_bytes_or_defer(is, || {});",
                            bytes_target(f)
                        ));
                    } else {
                        f.write_merge_from_field("wire_type", w);
                    }
                });
            }
            w.case_block("_", |w| {
                w.write_line(
                    "::protobuf::rt::read_unknown_or_skip_group(\
                    field_number, wire_type, is, self.mut_unknown_fields())?;",
                );
            });
        });
        w.write_line("Ok(None)");
    }
}

fn bytes_target(f: &FieldGen) -> String {
    if unpacked_repeated(f) {
        format!("self.{}.push_default()", f.rust_name)
    } else {
        format!("&mut self.{}", f.rust_name)
    }
}

fn resume_field(w: &mut CodeWriter, f: &FieldGen) {
    if chunk_bytes(f) {
        w.write_line(format!(
            "input.read_bytes_into_async(len, {}).await?;",
            bytes_target(f)
        ));
    } else if f.is_oneof() {
        w.write_line(format!(
            "let mut value = {}::default();",
            f.elem().rust_storage_type().to_code(&f.customize)
        ));
        w.write_line("input.merge_message_async(len, &mut value).await?;");
        w.write_line(format!(
            "self.{} = Some({}(value));",
            f.oneof().oneof_name,
            f.variant_path()
        ));
    } else {
        w.write_line(format!(
            "input.merge_message_async(len, self.{}.push_default()).await?;",
            f.rust_name
        ));
    }
}

#[test]
fn async_impls_are_selected_by_absolute_proto_name() {
    use protobuf::descriptor::FileDescriptorProto;
    use {gen, Customize};

    for package in &["kvrpcpb", "coprocessor", "other"] {
        let mut file = FileDescriptorProto::new();
        file.set_package(package.to_string());
        file.set_name("test.proto".to_owned());
        file.set_syntax("proto3".to_owned());
        for name in &[
            "Response",
            "Request",
            "BatchGetRequest",
            "BatchGetResponse",
            "KvPair",
            "GetResponse",
            "RawBatchGetRequest",
            "GetRequest",
            "LockInfo",
            "PrewriteResponse",
        ] {
            file.mut_message_type()
                .push_default()
                .set_name(name.to_string());
        }
        let generated = gen(&[file], &["test.proto".to_owned()], &Customize::default());
        let code = ::std::str::from_utf8(&generated[0].content).unwrap();
        let implementations: Vec<_> = code
            .lines()
            .filter_map(|s| s.strip_prefix("impl ::protobuf::async_codec::AsyncMessage for "))
            .collect();
        let expected: &[&str] = match *package {
            "kvrpcpb" => &[
                "BatchGetRequest {",
                "BatchGetResponse {",
                "KvPair {",
                "GetResponse {",
            ],
            "coprocessor" => &["Response {", "Request {"],
            _ => &[],
        };
        assert_eq!(implementations, expected);
        assert_eq!(code.matches("async fn ").count(), 2 * expected.len());
        assert_eq!(
            code.matches("async fn merge_from_async<").count(),
            expected.len()
        );
        assert_eq!(
            code.matches("async fn write_to_with_cached_sizes_async<")
                .count(),
            expected.len()
        );
    }
}
