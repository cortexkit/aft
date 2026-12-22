//! How often a fill attempts a merge of vector segments under the store's
//! writer.

use super::*;

const MERGE_LIMIT: usize = 2;
const HOUR_MS: u64 = 60 * 60 * 1000;

fn writer_attempts(run: impl FnOnce()) -> usize {
    MERGE_WRITER_ATTEMPTS.with(|attempts| attempts.set(0));
    run();
    MERGE_WRITER_ATTEMPTS.with(std::cell::Cell::get)
}

/// Sets the clock merges read, and restores the real one when dropped.
struct MergeClock;

impl MergeClock {
    fn at(now: u64) -> Self {
        MERGE_NOW_MS.with(|clock| clock.set(Some(now)));
        Self
    }
}

impl Drop for MergeClock {
    fn drop(&mut self) {
        MERGE_NOW_MS.with(|clock| clock.set(None));
    }
}

/// A family with four old vector segments over a limit of two, any one of
/// which fits the copy budget while no two do.
struct FullFamily {
    store: tempfile::TempDir,
    root: tempfile::TempDir,
    checkout: Arc<Checkout>,
    plane: VectorPlane,
    recorder: Recorder,
}

impl FullFamily {
    fn new() -> Self {
        let store = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        // Many functions a file, so that a segment holding one vector is far
        // below the size at which the two would be merged for being alike.
        for file in 0..4 {
            let functions = (0..400)
                .map(|i| format!("pub fn f{file}_{i}(value: u32) -> u32 {{\n    value + {i}\n}}\n"))
                .collect::<String>();
            write(root.path(), &format!("src/large{file}.rs"), &functions);
        }
        let checkout = bind(store.path(), root.path());
        let mut plane = Self::plane_of(&checkout);
        plane.merge.merge_at = usize::MAX;
        let mut recorder = Recorder::default();
        assert_eq!(fill(&plane, &mut recorder, 1).segments_published, 4);
        plane.merge.merge_at = MERGE_LIMIT;
        let loaded = plane.load().unwrap();
        let smallest = loaded
            .open
            .values()
            .map(|segment| VectorSegment::open(segment).unwrap().unwrap().len())
            .min()
            .unwrap();
        plane.merge.budget =
            2 * smallest as usize * VectorSectionsBuilder::bytes_per_vector(DIMENSIONS) - 1;
        Self {
            store,
            root,
            checkout,
            plane,
            recorder,
        }
    }

    fn plane_of(checkout: &Arc<Checkout>) -> VectorPlane {
        VectorPlane::new(Arc::clone(checkout), producer(), 100).with_merge_grace(Duration::ZERO)
    }

    fn idle_fills(&mut self, fills: usize) -> usize {
        let (plane, recorder) = (&self.plane, &mut self.recorder);
        writer_attempts(|| {
            for _ in 0..fills {
                let report = fill(plane, recorder, 1);
                assert_eq!((report.files_queued, report.merges), (0, 0));
            }
        })
    }
}

#[test]
fn a_rejected_merge_is_not_attempted_again_while_the_segments_are_the_same() {
    let mut family = FullFamily::new();
    let generation = family.plane.load().unwrap().generation;
    assert_eq!(family.idle_fills(10), 1);
    assert_eq!(family.plane.load().unwrap().generation, generation);

    // Another checkout of the repository sees the same segments.
    let other = Arc::new(
        Checkout::bind(
            Arc::new(DataLayer::new(8 << 20, 2)),
            family.store.path(),
            super::family(),
            family.root.path(),
        )
        .unwrap(),
    );
    let mut plane = FullFamily::plane_of(&other);
    plane.merge = family.plane.merge;
    assert!(other.view().is_some());
    family.plane = plane;
    family.checkout = other;
    assert_eq!(family.idle_fills(3), 0);
}

#[test]
fn small_segments_merge_with_each_other_and_not_into_much_larger_ones() {
    let mut family = FullFamily::new();
    assert_eq!(family.idle_fills(3), 1);
    let large = family.plane.load().unwrap();
    let large = large.open.keys().copied().collect::<HashSet<_>>();
    let before = answers(&family.plane, &family.checkout);
    let mut publish_small = |text: &[u8]| {
        // No checkout reads this vector, so merging it copies nothing.
        let mut unread = VectorSectionsBuilder::new(producer().model).unwrap();
        unread
            .add_vector(TextDigest::of(text), &vector_of("unread"))
            .unwrap();
        publish_vectors(&family.checkout, unread).unwrap();
        let mut merges = 0;
        let attempts = writer_attempts(|| {
            merges = fill(&family.plane, &mut family.recorder, 1).merges;
        });
        (attempts, merges)
    };
    // Up to the limit, small segments stay beside the large ones.
    for text in [b"one", b"two"] {
        assert_eq!(publish_small(text), (0, 0));
    }
    assert_eq!(publish_small(b"three"), (1, 1));
    let after = family.plane.load().unwrap();
    assert!(large.iter().all(|id| after.open.contains_key(id)));
    assert_eq!(after.open.len(), large.len() + 1);
    assert_eq!(answers(&family.plane, &family.checkout), before);
}

#[test]
fn a_rejected_merge_is_tried_again_after_an_hour() {
    let mut family = FullFamily::new();
    let start = unix_ms() + 1000;
    let _clock = MergeClock::at(start);
    assert_eq!(family.idle_fills(3), 1);
    // Stands in for checkouts that went away: more now fits than was measured.
    family.plane.merge.budget = ROUND_BYTES;
    let _clock = MergeClock::at(start + HOUR_MS);
    let attempts = writer_attempts(|| {
        assert_eq!(fill(&family.plane, &mut family.recorder, 1).merges, 1);
    });
    assert_eq!(attempts, 1);
}

#[test]
fn a_clock_set_back_does_not_extend_a_rejection() {
    let mut family = FullFamily::new();
    let start = unix_ms() + HOUR_MS;
    let _clock = MergeClock::at(start);
    assert_eq!(family.idle_fills(3), 1);
    let _clock = MergeClock::at(start - HOUR_MS / 2);
    assert_eq!(family.idle_fills(1), 1);
}

/// What more, smaller segments cost a meaning search: the same vectors and
/// files stored as eight segments of half the copy budget, and as those eight
/// plus eight small ones. Each layout is stored several times, because where
/// its blocks land in memory moves a search by more than the segments do.
#[test]
#[ignore = "release scaling measurement"]
fn meaning_search_latency_by_small_segment_count() {
    assert!(!cfg!(debug_assertions), "use a release build");
    const BIG: usize = 8;
    const SMALL: usize = 8;
    const SMALL_FILES: usize = 10;
    const CHUNKS: usize = 50;
    const QUERIES: usize = 32;
    const ROUNDS: usize = 416;
    const COPIES: usize = 4;
    const FIRST_SEARCHES: usize = 12;
    let cpu = || crate::clock::ThreadCpuSample::now();
    for dimensions in [384_usize, 1024] {
        let model = ModelIdentity {
            name: "probe".into(),
            revision: "1".into(),
            dimensions: dimensions as u32,
            normalized: false,
            text_template: 1,
            chunk_template: 1,
        };
        // Just over half the copy budget: too big to merge with its like.
        let per_segment =
            (ROUND_BYTES / 2) / VectorSectionsBuilder::bytes_per_vector(dimensions) + CHUNKS;
        let big_files = per_segment.div_ceil(CHUNKS);
        let files = BIG * big_files + SMALL * SMALL_FILES;
        let root = tempfile::tempdir().unwrap();
        let name = |file: usize| format!("src/f{file}.rs");
        for file in 0..files {
            write(root.path(), &name(file), &format!("// {file}\n"));
        }
        // Vectors around a few hundred shared directions, as chunks of one
        // project are, from a fixed generator.
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut noise = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 40) as f32 / (1_u32 << 24) as f32 - 0.5
        };
        let topics: Vec<Vec<f32>> = (0..256)
            .map(|_| (0..dimensions).map(|_| noise()).collect())
            .collect();
        let mut near = |topic: usize, spread: f32| -> Vec<f32> {
            topics[topic % topics.len()]
                .iter()
                .map(|value| value + spread * noise())
                .collect()
        };
        let vectors: Vec<Vec<f32>> = (0..files * CHUNKS)
            .map(|chunk| near(chunk / CHUNKS, 1.0))
            .collect();
        let queries: Vec<Vec<f32>> = (0..QUERIES).map(|query| near(query * 7, 1.5)).collect();

        let layout = |separate_small: bool| {
            let store = tempfile::tempdir().unwrap();
            let checkout = Checkout::bind_planes(
                Arc::new(DataLayer::new(1 << 30, 2)),
                store.path(),
                family(),
                root.path(),
                super::super::super::checkout::Planes {
                    callgraph: false,
                    ..super::super::super::checkout::Planes::ALL
                },
            )
            .unwrap();
            checkout.build().unwrap();
            let checkout = Arc::new(checkout);
            let mut segments: Vec<Vec<usize>> = (0..BIG)
                .map(|segment| (segment * big_files..(segment + 1) * big_files).collect())
                .collect();
            for small in 0..SMALL {
                let from = BIG * big_files + small * SMALL_FILES;
                let small_files = (from..from + SMALL_FILES).collect::<Vec<_>>();
                if separate_small {
                    segments.push(small_files);
                } else {
                    segments[small % BIG].extend(small_files);
                }
            }
            for files in segments {
                let mut builder = VectorSectionsBuilder::new(model.clone()).unwrap();
                for file in files {
                    let path = name(file).into_bytes();
                    let content = ContentKey::of(format!("// {file}\n").as_bytes());
                    let mut map = Vec::new();
                    let mut details = Vec::new();
                    for chunk in 0..CHUNKS {
                        let at = file * CHUNKS + chunk;
                        let text = TextDigest::of(&at.to_le_bytes());
                        builder.add_vector(text, &vectors[at]).unwrap();
                        map.push(Chunk {
                            text,
                            exported: chunk % 2 == 0,
                            failed: false,
                        });
                        details.push(ChunkDetail {
                            kind: 0,
                            start_line: chunk as u32,
                            end_line: chunk as u32 + 1,
                            name: format!("chunk_{at}"),
                            qualified_name: None,
                            snippet: String::new(),
                            failure: None,
                        });
                    }
                    builder
                        .add_chunk_map_with_details(
                            content,
                            &path,
                            &map,
                            FileDetails {
                                failure: None,
                                chunks: details,
                            },
                        )
                        .unwrap();
                }
                publish_vectors(&checkout, builder).unwrap();
            }
            let plane = VectorPlane::new(
                Arc::clone(&checkout),
                Producer::for_stored_model(model.clone()),
                100_000,
            );
            plane.refresh().unwrap();
            (store, checkout, plane)
        };
        // Even entries are the large segments alone, odd ones add the small.
        let layouts = (0..2 * COPIES)
            .map(|copy| layout(copy % 2 == 1))
            .collect::<Vec<_>>();
        let mut warm = vec![Vec::new(); layouts.len()];
        let mut first = vec![Vec::new(); layouts.len()];
        for round in 0..ROUNDS {
            let query = &queries[round % QUERIES];
            let mut expected: Option<Vec<String>> = None;
            for turn in 0..layouts.len() {
                let which = (turn + round) % layouts.len();
                let (_, checkout, plane) = &layouts[which];
                let view = checkout.view().unwrap();
                let start_cpu = cpu();
                let answer = plane.search(&view, query, 50, &|_| true).unwrap();
                let took = crate::clock::ThreadCpuSample::elapsed(start_cpu, cpu()).unwrap();
                let found = rows(&answer.results);
                assert_eq!(found.len(), 50);
                assert_eq!(*expected.get_or_insert_with(|| found.clone()), found);
                // The first pass over the queries reads the blocks in.
                if round >= QUERIES {
                    warm[which].push(took.as_secs_f64() * 1000.0);
                }
            }
        }
        // The first search after a publication also reads the segments' tables
        // and works out the checkout's members.
        for round in 0..FIRST_SEARCHES {
            for turn in 0..layouts.len() {
                let which = (turn + round) % layouts.len();
                let (_, checkout, _) = &layouts[which];
                let plane = VectorPlane::new(
                    Arc::clone(checkout),
                    Producer::for_stored_model(model.clone()),
                    100_000,
                );
                let view = checkout.view().unwrap();
                let start_cpu = cpu();
                plane.search(&view, &queries[round], 50, &|_| true).unwrap();
                let took = crate::clock::ThreadCpuSample::elapsed(start_cpu, cpu()).unwrap();
                first[which].push(took.as_secs_f64() * 1000.0);
            }
        }
        let median = |mut values: Vec<f64>| {
            values.sort_by(f64::total_cmp);
            values[values.len() / 2]
        };
        for (kind, times) in [("warm", &warm), ("first", &first)] {
            let of = |layout: usize| {
                let copies = times.iter().skip(layout).step_by(2);
                let each = copies.clone().cloned().map(median).collect::<Vec<_>>();
                (median(copies.flatten().copied().collect()), each)
            };
            let (large, large_each) = of(0);
            let (more, more_each) = of(1);
            println!(
                "PROBE {kind} dimensions={dimensions} vectors={} segments={}/{} median_cpu_ms={large:.3}/{more:.3} change={:+.2}% copies={large_each:.3?}/{more_each:.3?}",
                files * CHUNKS,
                layouts[0].2.load().unwrap().open.len(),
                layouts[1].2.load().unwrap().open.len(),
                (more / large - 1.0) * 100.0,
            );
        }
    }
}
