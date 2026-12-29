"""Scripted tool choices and assertions on the real CLI's returned tool results."""

import json
import re
import sys
from pathlib import Path


PREFIX = "mcp__ck__aft_"
TOOLS = {"search", "outline", "zoom", "callgraph", "inspect", "ast_search", "ast_replace"}
PROMPT = "CortexKit MCP smoke test: "
DONE = "CortexKit MCP smoke test complete: "
OUTSIDE_SYMBOL = "privateViridianCompass"
BEFORE = 'export const statusMessage = "relay-is-amber";'
AFTER = 'export const statusMessage = "relay-is-indigo";'


def require(condition, error):
    if not condition:
        raise ValueError(error)


def block_list(content):
    return [{"type": "text", "text": content}] if isinstance(content, str) else content


def text_blocks(content):
    return [block["text"] for block in block_list(content) if block["type"] == "text"]


def tool_id(index):
    return f"toolu_cortexkit_{index:02}"


class Scenario:
    def __init__(self, root):
        self.root = root
        self.steps = {
            "initial": [
                ("search", {"pattern": "cerulean-quartz"}, 'return "cerulean-quartz-beacon";',
                 "search returned the fixture source line"),
                ("outline", {"target": "src/caller.ts"}, "triggerSaffronRelay",
                 "outline returned the fixture symbol"),
                ("zoom", {"batch": [{"target": "src/beacon.ts", "symbols": "emitQuartzBeacon"}]},
                 "cerulean-quartz-beacon", "zoom returned the fixture body"),
                ("callgraph", {"op": "callers", "path": "src/beacon.ts", "symbol": "emitQuartzBeacon"},
                 "triggerSaffronRelay", "callgraph returned the fixture caller"),
                ("ast_replace", {"lang": "typescript", "pattern": BEFORE, "rewrite": AFTER,
                                 "paths": ["src/message.ts"]}, "message.ts", "ast_replace changed the project file"),
                ("outline", {"target": str(root / "outside.ts")}, None,
                 "outline refused the sibling file without leaking its symbol"),
            ],
            "restarted": [
                ("zoom", {"batch": [{"target": "src/message.ts", "symbols": "statusMessage"}]},
                 "relay-is-indigo", "zoom returned the edited text after the AFT restart"),
            ],
        }

    def record(self, scenario, label, detail):
        line = f"PASS {label} — {detail}"
        print(line, flush=True)
        with (self.root / f"checks-{scenario}.jsonl").open("a", encoding="utf-8") as log:
            print(json.dumps({"label": label, "line": line}), file=log)

    def check_catalog(self, scenario, request):
        names = [tool["name"] for tool in request.get("tools", [])]
        ck_names = sorted(name for name in names if name.startswith("mcp__ck__"))
        expected = sorted(PREFIX + name for name in TOOLS)
        require(ck_names == expected, f"Claude advertised {ck_names}; expected {expected}")
        require({"Read", "Bash"}.issubset(names), "missing Claude's built-in Read or Bash")
        if scenario == "initial":
            self.record(scenario, "exactly seven AFT tools beside Claude's built-in tools", ", ".join(ck_names))

    def check_result(self, scenario, index, step, result):
        tool, _, expected, label = step
        parts = text_blocks(result["content"])
        text = "\n".join(parts)
        require(parts, f"{tool} result had no text: {result!r}")
        if expected is None:
            require(OUTSIDE_SYMBOL not in text and "off-limits" not in text,
                    f"outside-file contents leaked: {text!r}")
            require(re.search(r"path_outside_(?:project_)?root|outside (?:the |allowed )?(?:project|root)|"
                              r"permission denied|not allowed to access", text, re.IGNORECASE),
                    f"expected a project-scope refusal, got: {text!r}")
        else:
            require(not result.get("is_error") and expected in text,
                    f"{tool} result {index} did not contain {expected!r}: {text!r}")
        if tool == "ast_replace":
            require((self.root / "project/src/message.ts").read_text() == AFTER + "\n",
                    "ast_replace did not write the exact replacement to disk")
        summary = " ".join(text.split())
        duplicate = ", repeated text block" if len(set(parts)) < len(parts) else ""
        self.record(scenario, label, f"{summary[:220]} ({len(parts)} text block(s){duplicate})")

    def reply(self, request):
        messages = request["messages"]
        prompts = [text for message in messages if message["role"] == "user"
                   for text in text_blocks(message["content"])]
        scenario, = [name for name in self.steps if PROMPT + name in prompts]
        steps = self.steps[scenario]
        last = messages[-1]
        results = [block for block in block_list(last["content"]) if block["type"] == "tool_result"]
        if results:
            require(last["role"] == "user" and len(results) == 1, "expected one returned tool result")
            result = results[0]
            ids = [tool_id(i) for i in range(len(steps))]
            index = ids.index(result["tool_use_id"])
            self.check_result(scenario, index, steps[index], result)
            index += 1
        else:
            require(PROMPT + scenario in text_blocks(last["content"]), "unexpected request after a tool call")
            self.check_catalog(scenario, request)
            index = 0
        if index == len(steps):
            return {"type": "text", "text": DONE + scenario}
        tool, args, _, _ = steps[index]
        return {"type": "tool_use", "id": tool_id(index), "name": PREFIX + tool, "input": args}


def report(root, scenario):
    events = [json.loads(line) for line in (root / f"claude-{scenario}.jsonl").read_text().splitlines()]
    result = events[-1]
    require(result.get("type") == "result" and not result.get("is_error")
            and result.get("result") == DONE + scenario, f"Claude Code did not finish: {result!r}")
    expected = [step[3] for step in Scenario(root).steps[scenario]]
    if scenario == "initial":
        expected.insert(0, "exactly seven AFT tools beside Claude's built-in tools")
    checks = {}
    for line in (root / f"checks-{scenario}.jsonl").read_text().splitlines():
        record = json.loads(line)
        checks[record["label"]] = record["line"]
    require(list(checks) == expected, f"incomplete tool transcript: {list(checks)}")
    print(*checks.values(), sep="\n")


if __name__ == "__main__":
    report(Path(sys.argv[1]), sys.argv[2])
