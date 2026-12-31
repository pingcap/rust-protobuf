use std::future::{poll_fn, Future};
use std::io::BufReader;
use std::task::{Context, Poll, Waker};

use kvproto::coprocessor::Response;
use kvproto::kvrpcpb::{BatchGetRequest, BatchGetResponse};
use kvproto::tikvpb::{BatchCommandsRequest, BatchCommandsResponse};
use protobuf::async_codec::{
    AsyncCodedInputStream, AsyncCodedOutputStream, AsyncMessage, Checkpoint,
};
use protobuf::{Message, ProtobufResult};

async fn yield_once() {
    let mut first = true;
    poll_fn(|cx| {
        if std::mem::take(&mut first) {
            cx.waker().wake_by_ref();
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await
}

// The caller controls the cadence, including across nested messages.
#[derive(Default)]
struct TestCheckpoint {
    bytes: usize,
    items: usize,
}

impl Checkpoint for TestCheckpoint {
    async fn checkpoint(&mut self, bytes: usize) {
        self.bytes += bytes;
        self.items += 1;
        if self.bytes >= 256 * 1024 || self.items >= 128 {
            *self = Self::default();
            yield_once().await;
        }
    }
}

fn run<T>(future: impl Future<Output = T> + Send) -> (T, usize) {
    let mut task = Box::pin(future);
    let mut cx = Context::from_waker(Waker::noop());
    for n in 0..10_000 {
        if let Poll::Ready(value) = task.as_mut().poll(&mut cx) {
            return (value, n);
        }
    }
    panic!("codec made no progress");
}

fn decode<M: AsyncMessage + Default>(wire: &[u8], depth: u32) -> (ProtobufResult<M>, usize) {
    let mut reader = BufReader::with_capacity(113, wire);
    let mut input = AsyncCodedInputStream::new(&mut reader, TestCheckpoint::default());
    input.set_recursion_limit(depth);
    let mut message = M::default();
    let (result, yields) = run(message.merge_from_async(&mut input));
    (result.map(|_| message), yields)
}

fn check<M: AsyncMessage + Default + PartialEq>(message: &M) -> (usize, usize) {
    let (encoded, writes) = run(message.write_to_bytes_async(TestCheckpoint::default()));
    let wire = encoded.unwrap();
    assert_eq!(wire.len(), wire.capacity());
    assert_eq!(wire, message.write_to_bytes().unwrap());
    let (decoded, reads) = decode::<M>(&wire, 100);
    assert_eq!(decoded.unwrap(), *message);
    (writes, reads)
}

#[test]
fn large_data_yields_inside_one_field_and_preserves_following_fields() {
    let mut resp = Response::default();
    resp.set_data(vec![42; 2 * 1024 * 1024 + 7]);
    resp.set_cache_last_version(55);
    resp.mut_batch_responses()
        .push_default()
        .set_data(vec![2, 3]);
    resp.mut_unknown_fields().add_varint(100, 9);
    let (writes, reads) = check(&resp);
    assert!(writes >= 8 && reads >= 8);
}

#[test]
fn buffered_large_field_reserves_once_and_still_yields() {
    let mut resp = Response::default();
    resp.set_data(vec![42; 12 * 1024 * 1024 + 1]);
    resp.set_cache_last_version(55);
    let wire = resp.write_to_bytes().unwrap();
    let mut decoded = Response::default();
    {
        let mut read = Box::pin(decoded.merge_from_bytes_async(&wire, TestCheckpoint::default()));
        assert!(read
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending());
    }
    // Dropping the future after the first chunk exposes the initial reservation.
    assert_eq!(decoded.data.len(), 256 * 1024);
    assert!(decoded.data.capacity() >= resp.data.len());

    let mut complete = Response::default();
    let (result, yields) = run(complete.merge_from_bytes_async(&wire, TestCheckpoint::default()));
    result.unwrap();
    assert_eq!(complete, resp);
    assert_eq!(yields, 48);

    // A fragmented reader must accept the same field and preserve the cadence.
    let (fragmented, reads) = decode::<Response>(&wire, 100);
    assert_eq!(fragmented.unwrap(), resp);
    assert_eq!(reads, yields);
}

#[test]
fn initial_reservation_uses_a_large_first_fragment() {
    use std::io::Read;

    let first = vec![42; 12 * 1024 * 1024];
    let tail = [7; 3];
    let reader = first.as_slice().chain(tail.as_slice());
    let mut input = AsyncCodedInputStream::new(reader, TestCheckpoint::default());
    let mut dst = Vec::new();
    {
        let len = (first.len() + tail.len()) as u32;
        let mut read = Box::pin(input.read_bytes_into_async(len, &mut dst));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(read.as_mut().poll(&mut cx).is_pending());
    }
    assert_eq!(dst.len(), 256 * 1024);
    assert_eq!(dst.capacity(), first.len());
}

#[test]
fn unverified_large_lengths_do_not_reserve_the_declared_size() {
    // A 32 MiB data field with only one byte available.
    let wire = [10, 0x80, 0x80, 0x80, 0x10, 42];
    let mut resp = Response::default();
    assert!(
        run(resp.merge_from_bytes_async(&wire, TestCheckpoint::default()))
            .0
            .is_err()
    );
    assert_eq!(resp.data.capacity(), 0);

    // A nested limit is only a wire claim, even when it covers the field.
    let mut reader = BufReader::with_capacity(3, wire.as_slice());
    let mut input = AsyncCodedInputStream::new(&mut reader, TestCheckpoint::default());
    let mut partial = Response::default();
    let claimed = 32 * 1024 * 1024 + 5;
    assert!(run(input.merge_message_async(claimed, &mut partial))
        .0
        .is_err());
    assert!(partial.data.capacity() < 32 * 1024 * 1024);
}

#[test]
fn repeated_keys_and_pairs_yield_during_writing_and_reading() {
    let mut req = BatchGetRequest::default();
    req.mut_context().set_region_id(7);
    req.set_version(99);
    req.set_need_commit_ts(true);
    let mut resp = BatchGetResponse::default();
    for i in 0..1025u64 {
        let key = i.to_le_bytes().to_vec();
        req.mut_keys().push(key.clone());
        let pair = resp.mut_pairs().push_default();
        pair.set_key(key);
        pair.set_value(vec![1; 32]);
        pair.set_commit_ts(i);
    }
    for (writes, reads) in [check(&req), check(&resp)] {
        assert!(writes >= 8 && reads >= 8);
    }
    req.mut_keys().push(Vec::new());
    req.mut_keys().push(vec![5; 512 * 1024 + 1]);
    check(&req);
}

#[track_caller]
fn check_yields<M: AsyncMessage + Default + PartialEq>(message: &M, minimum: usize) {
    let (writes, reads) = check(message);
    assert!(
        writes >= minimum && reads >= minimum,
        "writes={}, reads={}",
        writes,
        reads
    );
}

#[test]
fn large_nested_payloads_yield_inside_each_batch_command() {
    // Each command carries a single large field, so it must yield within the payload.
    let payload = || vec![7; 1024 * 1024];
    let mut req = BatchCommandsRequest::default();
    let prewrite = req.mut_requests().push_default().mut_prewrite();
    prewrite.mut_mutations().push_default().set_value(payload());
    prewrite.mut_secondaries().push(vec![1]);
    check_yields(&req, 4);

    let mut batch = BatchCommandsResponse::default();
    let cmd = batch.mut_responses().push_default();
    cmd.mut_scan()
        .mut_pairs()
        .push_default()
        .set_value(payload());
    check_yields(cmd, 4);
    cmd.mut_coprocessor()
        .mut_batch_responses()
        .push_default()
        .set_data(payload());
    check_yields(cmd, 4);
    cmd.mut_get().set_value(payload());
    check_yields(cmd, 4);
    cmd.mut_pessimistic_lock().mut_values().push(payload());
    check_yields(cmd, 4);
}

#[test]
fn repeated_fields_yield_inside_coprocessor_and_transaction_commands() {
    use kvproto::{coprocessor, kvrpcpb};

    let mut cop = coprocessor::Request::default();
    let task = cop.mut_tasks().push_default();
    let mut scan = kvrpcpb::ScanLockResponse::default();
    let mut commit = kvrpcpb::CommitRequest::default();
    let mut resolve = kvrpcpb::ResolveLockRequest::default();
    let mut lock = kvrpcpb::PessimisticLockRequest::default();
    for i in 0..256u64 {
        let key = i.to_le_bytes();
        task.mut_ranges().push_default().set_start(key.to_vec());
        scan.mut_locks().push_default().set_lock_version(i);
        commit.mut_keys().push(key.to_vec());
        resolve.mut_txn_infos().push_default().set_txn(i);
        lock.mut_mutations().push_default().set_key(key.to_vec());
    }
    check_yields(&cop, 2);
    check_yields(&scan, 2);
    check_yields(&commit, 2);
    check_yields(&resolve, 2);
    check_yields(&lock, 2);
}

#[test]
fn mixed_batches_preserve_oneofs_ids_unknown_fields_and_order() {
    let mut req = BatchCommandsRequest::default();
    req.mut_requests().push_default().mut_get().set_key(vec![1]);
    let batch = req.mut_requests().push_default().mut_batch_get();
    for _ in 0..300 {
        batch.mut_keys().push(vec![7; 27]);
    }
    req.set_request_ids(vec![8, 300]);
    req.set_client_send_time_ns(123);
    let (writes, reads) = check(&req);
    assert!(writes > 0 && reads > 0);

    let mut resp = BatchCommandsResponse::default();
    let cop = resp.mut_responses().push_default().mut_coprocessor();
    cop.set_data(vec![7; 1024 * 1024]);
    let batch = resp.mut_responses().push_default().mut_batch_get();
    batch.mut_pairs().push_default().set_value(vec![9; 200]);
    batch.mut_error().set_abort("abort".to_owned());
    resp.mut_responses()
        .push_default()
        .mut_get()
        .set_value(vec![3]);
    resp.set_request_ids(vec![5, 42, 8]);
    resp.mut_unknown_fields()
        .add_length_delimited(123, vec![1, 0]);
    resp.set_tikv_send_time_ns(456);
    let (writes, reads) = check(&resp);
    assert!(writes >= 4 && reads >= 4);
}

#[test]
fn small_messages_and_unselected_commands_do_not_suspend() {
    let mut req = BatchGetRequest::default();
    assert_eq!(check(&req), (0, 0));
    req.set_version(1);
    assert_eq!(check(&req), (0, 0));
    let mut batch = BatchCommandsRequest::default();
    batch
        .mut_requests()
        .push_default()
        .mut_get()
        .set_key(vec![1, 2]);
    assert_eq!(check(&batch), (0, 0));
}

#[test]
fn malformed_fields_and_nested_limits_are_rejected() {
    // Outer request, then BatchGet oneof, then an empty context.
    let wire = [10, 4, 58, 2, 10, 0];
    assert!(decode::<BatchCommandsRequest>(&wire, 3).0.is_ok());
    assert!(decode::<BatchCommandsRequest>(&wire, 2).0.is_err());
    for invalid in [
        &[10, 4, 58, 3, 10, 0][..],
        &[10, 5, 58, 2, 10, 0],
        &[10, 1, 56],
        &[10, 1, 255],
    ] {
        assert!(decode::<BatchCommandsRequest>(invalid, 100).0.is_err());
    }
    assert!(decode::<BatchGetRequest>(&[16, 1], 100).0.is_err());
    let mut resp = Response::default();
    resp.set_data(vec![9; 512 * 1024]);
    let mut wire = resp.write_to_bytes().unwrap();
    wire.pop();
    assert!(decode::<Response>(&wire, 100).0.is_err());
}

#[test]
fn cancellation_keeps_only_the_initialized_prefix() {
    let mut resp = Response::default();
    resp.set_data(vec![7; 1024 * 1024]);
    let wire = resp.write_to_bytes().unwrap();
    let mut cx = Context::from_waker(Waker::noop());
    let mut output = AsyncCodedOutputStream::with_capacity(wire.len(), TestCheckpoint::default());
    {
        let mut write = Box::pin(resp.write_to_with_cached_sizes_async(&mut output));
        assert!(write.as_mut().poll(&mut cx).is_pending());
    }
    let output = output.into_bytes();
    assert!(!output.is_empty() && output.len() < wire.len());
    assert_eq!(output, wire[..output.len()]);

    let mut reader = wire.as_slice();
    let mut partial = Response::default();
    {
        let mut input = AsyncCodedInputStream::new(&mut reader, TestCheckpoint::default());
        let mut read = Box::pin(partial.merge_from_async(&mut input));
        assert!(read.as_mut().poll(&mut cx).is_pending());
    }
    assert_eq!(reader, &wire[output.len()..]);
    assert!(!partial.data.is_empty() && partial.data.len() < resp.data.len());
    assert_eq!(partial.data, resp.data[..partial.data.len()]);
}

#[test]
fn packed_ids_and_duplicate_oneofs_follow_sync_merge() {
    // First a Get, then a BatchGet with version 17, followed by packed IDs.
    let wire = [10, 6, 10, 0, 58, 2, 24, 17, 18, 3, 1, 128, 1];
    let mut expected = BatchCommandsRequest::default();
    expected.merge_from_bytes(&wire).unwrap();
    let (actual, _) = decode::<BatchCommandsRequest>(&wire, 100);
    assert_eq!(actual.unwrap(), expected);
}

#[test]
fn grpc_body_round_trips_across_fragment_and_checkpoint_boundaries() {
    use grpcio::{pb_de, pb_ser, GrpcSlice, MessageReader};

    let mut batch = BatchCommandsResponse::default();
    batch
        .mut_responses()
        .push_default()
        .mut_coprocessor()
        .set_data((0..=255).cycle().take(800_001).collect());
    batch.set_request_ids(vec![123]);
    let mut expected = GrpcSlice::default();
    pb_ser(&batch, &mut expected).unwrap();
    let (encoded, _) = run(batch.write_to_bytes_async(TestCheckpoint::default()));
    let vec = encoded.unwrap();
    let ptr = vec.as_ptr();
    let actual = GrpcSlice::from(vec);
    assert_eq!(ptr, actual.as_slice().as_ptr());
    assert_eq!(actual.as_slice(), expected.as_slice());

    let slices: Vec<_> = actual.as_slice().chunks(997).map(GrpcSlice::from).collect();
    let reader = || MessageReader::new(slices.as_slice().into());
    let mut body = reader();
    let mut decoded = BatchCommandsResponse::default();
    let (result, yields) = run(decoded.merge_from_async(&mut AsyncCodedInputStream::new(
        &mut body,
        TestCheckpoint::default(),
    )));
    result.unwrap();
    assert!(yields >= 3);
    assert!(body.is_empty());
    assert_eq!(decoded, pb_de::<BatchCommandsResponse>(reader()).unwrap());
}

#[test]
fn default_stream_write_appends_and_slice_merge_keeps_existing_fields() {
    let mut first = BatchGetRequest::default();
    first.set_version(314);
    first.mut_keys().push(vec![1; 32]);
    let mut second = BatchGetRequest::default();
    second.mut_keys().push(vec![2; 600_000]);

    let mut output = AsyncCodedOutputStream::new(TestCheckpoint::default());
    run(first.write_to_async(&mut output)).0.unwrap();
    let (result, writes) = run(second.write_to_async(&mut output));
    result.unwrap();
    assert!(writes >= 2);
    let mut expected = first.write_to_bytes().unwrap();
    let suffix = second.write_to_bytes().unwrap();
    expected.extend_from_slice(&suffix);
    assert_eq!(output.into_bytes(), expected);

    let (result, reads) = run(first.merge_from_bytes_async(&suffix, TestCheckpoint::default()));
    result.unwrap();
    assert!(reads >= 2);
    assert_eq!(first.get_version(), 314);
    assert_eq!(first.get_keys().len(), 2);
    assert_eq!(first.get_keys()[1], second.get_keys()[0]);
}

#[test]
fn nested_messages_share_checkpoint_progress() {
    let mut batch = BatchCommandsResponse::default();
    for i in 0..3 {
        batch
            .mut_responses()
            .push_default()
            .mut_coprocessor()
            .set_data(vec![i; 100 * 1024]);
    }
    // Each child is small enough to finish without a checkpoint by itself.
    assert_eq!(check(&batch), (1, 1));
}

#[test]
fn scheduling_starts_with_wire_io_even_when_size_traverses_many_pairs() {
    let mut batch = BatchGetResponse::default();
    for _ in 0..128 {
        batch.mut_pairs().push_default().set_value(vec![3; 12]);
    }
    let mut output = AsyncCodedOutputStream::new(TestCheckpoint::default());
    {
        let mut write = Box::pin(batch.write_to_async(&mut output));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(write.as_mut().poll(&mut cx).is_pending());
    }
    // The header and value each report progress, so 128 writes cover 64 pairs.
    assert!(batch.get_pairs().iter().all(|p| p.get_cached_size() > 0));
    batch.mut_pairs().truncate(64);
    assert_eq!(output.into_bytes(), batch.write_to_bytes().unwrap());
}

#[test]
fn checkpoint_reports_each_key_and_can_resume_on_another_thread() {
    let mut req = BatchGetRequest::default();
    req.mut_keys().push(Vec::new());
    req.mut_keys().push(vec![7; 128]);
    req.set_version(1);
    let mut written = Vec::new();
    let (wire, yields) = run(req.write_to_bytes_async(|n| {
        written.push(n);
        std::future::ready(())
    }));
    let wire = wire.unwrap();
    assert_eq!(yields, 0);
    // Each key includes a tag and a one- or two-byte length prefix.
    assert_eq!(written, [2, 131, 2]);

    let mut decoded = BatchGetRequest::default();
    let mut read = Vec::new();
    let mut task = Box::pin(decoded.merge_from_bytes_async(&wire, |n| {
        read.push(n);
        yield_once()
    }));
    // Suspend with a partially consumed CodedInputStream and resume it elsewhere.
    let mut cx = Context::from_waker(Waker::noop());
    assert!(task.as_mut().poll(&mut cx).is_pending());
    let (result, yields) =
        std::thread::scope(|scope| scope.spawn(move || run(task)).join().unwrap());
    result.unwrap();
    assert_eq!(yields, 2);
    assert_eq!(read, written);
    assert_eq!(decoded, req);
}

#[test]
fn nested_headers_and_payload_chunks_are_counted_once() {
    let mut batch = BatchCommandsResponse::default();
    let cop = batch.mut_responses().push_default().mut_coprocessor();
    cop.set_data(vec![42; 600_000]);
    cop.set_cache_last_version(10);
    batch
        .mut_responses()
        .push_default()
        .mut_batch_get()
        .mut_pairs()
        .push_default()
        .set_value(vec![3; 10]);
    batch.mut_unknown_fields().add_varint(100, 3);

    let mut written = Vec::new();
    let (wire, writes) = run(batch.write_to_bytes_async(|n| {
        written.push(n);
        yield_once()
    }));
    let wire = wire.unwrap();
    assert_eq!(wire, batch.write_to_bytes().unwrap());
    assert_eq!(written.iter().sum::<usize>(), wire.len());
    assert!(written.iter().all(|&n| n > 0));
    assert_eq!(writes, written.len());

    let mut decoded = BatchCommandsResponse::default();
    let mut read = Vec::new();
    let (result, reads) = run(decoded.merge_from_bytes_async(&wire, |n| {
        read.push(n);
        std::future::ready(())
    }));
    result.unwrap();
    assert_eq!(reads, 0);
    assert_eq!(read, written);
    assert_eq!(decoded, batch);
}

#[test]
fn byte_fields_match_sync_at_varint_and_chunk_boundaries() {
    let mut expected = Vec::new();
    let mut total = 0usize;
    let mut output = AsyncCodedOutputStream::new(|n| {
        total += n;
        std::future::ready(())
    });
    {
        let mut sync = protobuf::CodedOutputStream::vec(&mut expected);
        for (number, len) in [
            (1, 0),
            (15, 127),
            (16, 128),
            (127, 256 * 1024),
            (protobuf::wire_format::FIELD_NUMBER_MAX, 256 * 1024 + 1),
        ] {
            let bytes = vec![42; len];
            sync.write_bytes(number, &bytes).unwrap();
            run(output.write_bytes_async(number, &bytes)).0.unwrap();
        }
        sync.flush().unwrap();
    }
    assert_eq!(output.into_bytes(), expected);
    assert_eq!(total, expected.len());
}
