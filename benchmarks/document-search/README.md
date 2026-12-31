# Document word-search benchmark

Build the real AFT binary with `cargo build --profile stage -p agent-file-tools --bin aft`, then run:

```sh
python3 benchmarks/document-search/quality.py --binary target/stage/aft
```

The script downloads [XQuAD](https://github.com/google-deepmind/xquad) and [Belebele](https://huggingface.co/datasets/facebook/belebele) (CC BY-SA 4.0) at run time. Nothing from either dataset is committed. It groups each dataset's distinct paragraphs in fours in generated Word files, and runs each language's original questions on its own corpus. It uses no answer options or annotations for ranking. A hit is correct when its file and source-line range contain the target paragraph. The reference is BM25 with unmodified Unicode word spellings on the same passages, k1=1.2 and b=0.5. Output includes each dataset/language and the pooled first-hit and first-five rates per language. It also groups misses by the share of question words present in the target after case folding, removing accents, and treating all Turkish i spellings alike. `--limit`, `--dataset`, and `--language` are useful for a smoke run and do not shrink the search corpus.

Temporary corpora go in the system temporary directory by default and are deleted after each run. If you pass `--workdir`, choose a location outside Git: search intentionally skips documents in Git checkouts unless named directly.

The warm-cache latency case is separate and runs with the same optimized profile:

```sh
AFT_TEST_AFT_BINARY="$PWD/target/stage/aft" cargo test --features test-hooks -p agent-file-tools --test integration -- document_search_measure_saved_corpus --ignored --nocapture
```

That case fills the real document cache and folder list for 5,000 Word documents with about 100 KB of extracted text each. It reports end-to-end times for three five-word questions: one with selective hits, one with no hits, and one with a word in almost every file. The integration harness uses the optimized binary named by `AFT_TEST_AFT_BINARY`. These benchmarks are not CI jobs.
