#!/usr/bin/env python3
"""Compare document passage search in the real AFT binary with plain BM25."""

import argparse
from collections import Counter, defaultdict
from contextlib import contextmanager
import json
import math
from pathlib import Path
import random
import re
import subprocess
import tempfile
import unicodedata
from urllib.request import urlopen
from xml.sax.saxutils import escape
import zipfile


LANGUAGES = {"en": "eng_Latn", "de": "deu_Latn", "tr": "tur_Latn", "el": "ell_Grek"}
XQUAD = "https://raw.githubusercontent.com/google-deepmind/xquad/master/xquad.{}.json"
BELEBELE = "https://huggingface.co/datasets/facebook/belebele/resolve/main/data/{}.jsonl"
W = "http://schemas.openxmlformats.org/wordprocessingml/2006/main"
REL = "http://schemas.openxmlformats.org/officeDocument/2006/relationships"
WORDS = re.compile(r"[^\W_]+(?:['’][^\W_]+)*", re.UNICODE)


def download(url):
    with urlopen(url, timeout=60) as response:
        return response.read().decode("utf-8")


def rows(dataset, language):
    if dataset == "XQuAD":
        data = json.loads(download(XQUAD.format(language)))
        for article in data["data"]:
            for entry in article["paragraphs"]:
                for qa in entry["qas"]:
                    yield qa["id"], entry["context"], qa["question"]
    else:
        for line in download(BELEBELE.format(LANGUAGES[language])).splitlines():
            entry = json.loads(line)
            ident = json.dumps((entry["link"], entry["question_number"]), separators=(",", ":"))
            yield ident, entry["flores_passage"], entry["question"]


def docx(path, paragraphs):
    body = "".join(f'<w:p><w:r><w:t xml:space="preserve">{escape(text)}</w:t></w:r></w:p>'
                   for text in paragraphs)
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as doc:
        doc.writestr("[Content_Types].xml", '<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">'
                     '<Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>')
        doc.writestr("_rels/.rels", '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
                     f'<Relationship Id="main" Type="{REL}/officeDocument" Target="word/document.xml"/></Relationships>')
        doc.writestr("word/document.xml", f'<w:document xmlns:w="{W}"><w:body>{body}</w:body></w:document>')


def passages(name, paragraphs):
    """The same cuts as the extractor's unheaded, single-line Word paragraphs."""
    start = end = length = 0
    contents = []
    for line, paragraph in enumerate(paragraphs, 1):
        if contents and (length >= 1400 or length + 1 + len(paragraph) > 2000):
            yield name, start, end, "\n".join(contents)
            contents, start, length = [], 0, 0
        if len(paragraph) > 2000:
            while paragraph:
                head = paragraph[:2000]
                if len(paragraph) > 2000:
                    boundaries = [i for i in range(1, 2001) if paragraph[i].isspace()]
                    sentences = [i for i in boundaries if i >= 1000 and paragraph[i - 1] in '.!?。！？']
                    head = paragraph[:(sentences or boundaries or [2000])[-1]]
                yield name, line, line, head
                paragraph = paragraph[len(head):].lstrip()
            continue
        length += len(paragraph) + bool(contents)
        start, end = start or line, line
        contents.append(paragraph)
    if contents:
        yield name, start, end, "\n".join(contents)


class BM25:
    def __init__(self, corpus):
        self.corpus = corpus
        self.postings = defaultdict(list)
        lengths = []
        for i, (_, _, _, text) in enumerate(corpus):
            terms = WORDS.findall(text)
            lengths.append(len(terms))
            for word, frequency in Counter(terms).items():
                self.postings[word].append((i, frequency))
        average = sum(lengths) / len(lengths)
        self.normalizers = [1.2 * (0.5 + 0.5 * length / average) for length in lengths]

    def search(self, question):
        scores = defaultdict(float)
        for word in sorted(set(WORDS.findall(question))):
            posting = self.postings[word]
            idf = math.log1p((len(self.corpus) - len(posting) + 0.5) / (len(posting) + 0.5))
            for i, frequency in posting:
                scores[i] += idf * frequency * 2.2 / (frequency + self.normalizers[i])
        return [self.corpus[i][:3] for i in sorted(scores, key=lambda i: (-scores[i], i))[:5]]


@contextmanager
def aft(binary, project, storage, settings=None, env=None, on_start=None):
    proc = subprocess.Popen([binary], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                             text=True, encoding="utf-8", bufsize=1, env=env)
    serial = 0

    def call(command, **params):
        nonlocal serial
        serial += 1
        ident = str(serial)
        proc.stdin.write(json.dumps({"id": ident, "command": command, **params}) + "\n")
        proc.stdin.flush()
        for line in proc.stdout:
            reply = json.loads(line)
            if reply.get("id") == ident:
                if not reply.get("success"):
                    raise RuntimeError(f"AFT failed {command}: {reply.get('code', 'unknown cause')}")
                return reply
        raise RuntimeError(f"AFT stopped during {command}")

    try:
        call("configure", harness="opencode", project_root=str(project), storage_dir=str(storage),
             config=[{"tier": "user", "source": "<document-search-bench>", "doc": json.dumps(
                 settings or {"indexes": {"trigram": True, "semantic": False, "callgraph": False}})}])
        if on_start is not None:
            on_start(proc.pid)
        yield call
    finally:
        if proc.poll() is None:
            proc.terminate()
        proc.wait(timeout=15)


def folded(text):
    return "".join(ch for ch in unicodedata.normalize("NFD", text.casefold())
                   if not unicodedata.category(ch).startswith("M")).replace("ı", "i")


def overlap_band(question, target):
    asked = set(WORDS.findall(folded(question)))
    available = set(WORDS.findall(folded(target)))
    if not asked:
        return "no_words"
    shared = len(asked & available) / len(asked)
    return "below_25pct" if shared < 0.25 else "25_to_59pct" if shared < 0.60 else "at_least_60pct"


def evaluate(binary, workdir, dataset, language, limit):
    questions = [(ident, unicodedata.normalize("NFC", " ".join(text.split())), question)
                 for ident, text, question in rows(dataset, language)]
    paragraphs = sorted({text for _, text, _ in questions})
    random.Random(2026).shuffle(paragraphs)
    project = workdir / "project"
    project.mkdir()
    known = {}
    corpus = []
    for offset in range(0, len(paragraphs), 4):
        file = f"entry-{offset // 4:04d}.docx"
        chunk = paragraphs[offset:offset + 4]
        docx(project / file, chunk)
        corpus.extend(passages(file, chunk))
        for line, text in enumerate(chunk, 1):
            known[text] = (file, line)
    baseline = BM25(corpus)
    if limit:
        random.Random(31).shuffle(questions)
        questions = questions[:limit]
    stats = Counter()
    with aft(binary, project, workdir / "storage") as call:
        for file in sorted(project.iterdir()):
            reply = call("read", file=str(file))
            if reply.get("kind") != "document":
                raise RuntimeError(f"AFT did not extract the generated Word file {file}: {list(reply)}")
        for i, (_, text, question) in enumerate(questions, 1):
            expected_file, expected_line = known[text]
            reply = call("tool_call", name="search", session_id="document-search-bench",
                         arguments={"query": question, "topK": 5})
            if any(reply.get(key) for key in ("documents_pending", "documents_unreadable",
                                               "documents_over_limit", "document_walk_incomplete")):
                raise RuntimeError(f"Incomplete coverage on {dataset}/{language} item {i}: {reply}")
            actual = [(Path(row["file"]).name, row["start_line"], row["end_line"])
                      for row in reply.get("results", []) if row.get("lane") == "document"]
            plain = baseline.search(question)

            def correct(hit):
                file, first, last = hit
                return file == expected_file and first <= expected_line <= last

            for name, results in (("aft", actual), ("bm25", plain)):
                stats[f"{name}_first"] += bool(results and correct(results[0]))
                stats[f"{name}_five"] += any(map(correct, results))
            band = overlap_band(question, text)
            stats[f"queries_{band}"] += 1
            if not any(map(correct, actual)):
                stats[f"top_five_misses_{band}"] += 1
            if not actual or not correct(actual[0]):
                stats[f"misses_{band}"] += 1
                stats["misses_no_rows"] += not actual
                stats["misses_same_file"] += bool(actual and actual[0][0] == expected_file)
                stats["misses_baseline_right"] += bool(plain and correct(plain[0]))
            if i % 200 == 0:
                print(f"{dataset}/{language}: {i}/{len(questions)} questions", flush=True)
    stats["questions"] = len(questions)
    if stats["misses_no_rows"] == len(questions):
        raise RuntimeError(f"Every query returned no document passages for {dataset}/{language}: {project}")
    return stats


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("target/stage/aft"))
    parser.add_argument("--workdir", type=Path, default=Path(tempfile.gettempdir()),
                        help="directory outside Git under which to create temporary corpora")
    parser.add_argument("--limit", type=int, help="evaluate only this many questions per dataset/language for a smoke run")
    parser.add_argument("--language", action="append", choices=list(LANGUAGES))
    parser.add_argument("--dataset", action="append", choices=["XQuAD", "Belebele"])
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    workdir = args.workdir.resolve()
    if any((parent / ".git").exists() for parent in (workdir, *workdir.parents)):
        parser.error("--workdir must be outside a Git checkout: search skips documents inside Git")
    workdir.mkdir(parents=True, exist_ok=True)
    totals = defaultdict(Counter)
    for dataset in args.dataset or ("XQuAD", "Belebele"):
        for language in args.language or LANGUAGES:
            print(f"Fetching {dataset}/{language}", flush=True)
            with tempfile.TemporaryDirectory(prefix="corpus-", dir=workdir) as directory:
                stats = evaluate(str(binary), Path(directory), dataset, language, args.limit)
            totals[language].update(stats)
            print(json.dumps({"dataset": dataset, "language": language, **stats}, sort_keys=True), flush=True)
    print("\nLanguage | Questions | AFT first | AFT top 5 | BM25 first | BM25 top 5")
    print("---|---:|---:|---:|---:|---:")
    for language, stats in totals.items():
        n = stats["questions"]
        rates = " | ".join(f"{stats[key] / n:.1%}" for key in ("aft_first", "aft_five", "bm25_first", "bm25_five"))
        print(f"{language} | {n} | {rates}")


if __name__ == "__main__":
    main()
