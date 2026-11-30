use super::*;

#[tokio::test]
async fn bus_views_without_hooks_put_no_keys() {
    let mut writer = RecordingWriter::default();
    Publication::new(&NoticeViewsReady::default())
        .sync_with_hooks(&mut writer, None)
        .await
        .unwrap();
    assert!(writer.writes().is_empty());
}

#[tokio::test]
async fn bus_views_oversized_is_skipped_not_truncated_and_changes_republish() {
    let mut writer = RecordingWriter::default();
    let ready = NoticeViewsReady::default();
    let mut publication = Publication::new(&ready);
    let cap = declaration().max_value_bytes as usize;
    let values = [
        ("oversize".into(), vec![b'x'; cap + 1]),
        ("at-limit".into(), vec![b'y'; cap]),
    ];
    publication.sync(&mut writer, &values).await.unwrap();
    assert_eq!(publication.skipped.len(), 1);
    assert_eq!(writer.writes(), [(key("at-limit"), vec![b'y'; cap])]);

    publication.begin_attachment();
    publication.sync(&mut writer, &values).await.unwrap();
    assert_eq!(publication.skipped.len(), 1);
    assert_eq!(writer.reads, [key("at-limit")]);
    assert_eq!(writer.writes().len(), 1);

    publication
        .sync(&mut writer, &[("at-limit".into(), b"revised".to_vec())])
        .await
        .unwrap();
    assert_eq!(writer.writes()[1], (key("at-limit"), b"revised".to_vec()));
}

fn views() -> [(String, Vec<u8>); 3] {
    [
        ("tp1:tool", "tool view"),
        ("nv1:first", "first notice view"),
        ("nv1:second", "second notice view"),
    ]
    .map(|(pin, value)| (pin.into(), value.as_bytes().to_vec()))
}

async fn initial_publication<'a>(
    ready: &'a NoticeViewsReady,
    writer: &mut RecordingWriter,
    values: &[(String, Vec<u8>)],
) -> Publication<'a> {
    let mut publication = Publication::new(ready);
    publication.sync(writer, values).await.unwrap();
    assert!(writer.reads.is_empty());
    assert_eq!(writer.writes().len(), values.len());
    assert!(ready.wait(Duration::ZERO).await);
    publication
}

#[tokio::test]
async fn reconnect_to_empty_bucket_rewrites_every_view() {
    let ready = NoticeViewsReady::default();
    let values = views();
    let mut writer = RecordingWriter::default();
    let mut publication = initial_publication(&ready, &mut writer, &values).await;

    let mut empty_bucket = RecordingWriter::default();
    publication.begin_attachment();
    let ready_before_repair = ready.wait(Duration::ZERO).await;
    publication.sync(&mut empty_bucket, &values).await.unwrap();

    assert_eq!(empty_bucket.writes(), writer.writes());
    assert!(!ready_before_repair);
    assert!(ready.wait(Duration::ZERO).await);
}

#[tokio::test]
async fn reconnect_to_intact_bucket_checks_every_view_without_rewriting() {
    let ready = NoticeViewsReady::default();
    let values = views();
    let mut writer = RecordingWriter::default();
    let mut publication = initial_publication(&ready, &mut writer, &values).await;
    writer.writes.clear();

    publication.begin_attachment();
    publication.sync(&mut writer, &values).await.unwrap();
    assert_eq!(writer.reads, values.each_ref().map(|(pin, _)| key(pin)));
    assert!(writer.writes().is_empty());
    assert!(ready.wait(Duration::ZERO).await);

    writer.reads.clear();
    publication.sync(&mut writer, &values).await.unwrap();
    assert!(writer.reads.is_empty());
    assert!(writer.writes().is_empty());
}

#[tokio::test]
async fn reconnect_to_bucket_with_stale_view_rewrites_only_that_view() {
    let ready = NoticeViewsReady::default();
    let values = views();
    let mut writer = RecordingWriter::default();
    let mut publication = initial_publication(&ready, &mut writer, &values).await;
    let (pin, bytes) = &values[1];
    let stale_key = key(pin);
    writer
        .stored
        .insert(stale_key.clone(), bytes::Bytes::from_static(b"stale"));
    writer.writes.clear();

    publication.begin_attachment();
    publication.sync(&mut writer, &values).await.unwrap();

    assert_eq!(writer.writes(), [(stale_key, bytes.clone())]);
    assert!(ready.wait(Duration::ZERO).await);
}

#[tokio::test]
async fn reconnect_leaves_notices_pending_until_all_repairs_are_acknowledged() {
    use futures_util::FutureExt;

    let ready = NoticeViewsReady::default();
    let values = views();
    let mut writer = RecordingWriter::default();
    let mut publication = initial_publication(&ready, &mut writer, &values).await;

    let mut empty_bucket = RecordingWriter {
        reject_put: Some(key(&values[2].0)),
        ..Default::default()
    };
    publication.begin_attachment();
    ready.defer(PullRecord {
        id: "queued".into(),
        bytes: Vec::new(),
    });
    assert_eq!(
        publication.sync(&mut empty_bucket, &values).await,
        Err("put_not_acknowledged")
    );
    assert_eq!(empty_bucket.writes(), &writer.writes()[..2]);
    assert!(!ready.wait(Duration::ZERO).await);
    assert!(ready.next_pending().now_or_never().is_none());

    empty_bucket.reject_put = None;
    publication.begin_attachment();
    publication.sync(&mut empty_bucket, &values).await.unwrap();
    assert_eq!(empty_bucket.writes(), writer.writes());
    assert!(ready.wait(Duration::ZERO).await);
    assert_eq!(
        ready.next_pending().now_or_never().flatten().unwrap().id,
        "queued"
    );
}
