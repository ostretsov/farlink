#!/usr/bin/env python3
"""Turn failed `cargo test` output into GitHub annotations.

Job logs can only be read when signed in to GitHub; annotations are public
(the run page and `GET /repos/{owner}/{repo}/check-runs/{job}/annotations`).
So a failed test step names its failing tests, where they panicked and the
start of the message for anyone (and any tool) looking at the run.

Usage: annotate-test-failures.py OUTPUT_FILE   (the step's saved output)
Prints `::error ...` lines; always exits 0 (the test step already failed).
"""

import re
import sys

# GitHub shows at most 10 error annotations per step; keep one for the summary.
MAX_ANNOTATIONS = 9
MAX_MESSAGE = 3000
MAX_LINES = 25

ANSI = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")
STDOUT_HEADER = re.compile(r"^---- (\S+) stdout ----$")
PANIC = re.compile(r"^thread '.*' (?:\(\d+\) )?panicked at ([^:]+):(\d+):\d+:?(.*)$")
RESULT = re.compile(r"^test result: FAILED\. (\d+) passed; (\d+) failed")
COMPILE_ERROR = re.compile(r"^error(\[E\d+\])?: (.*)$")
COMPILE_AT = re.compile(r"^\s*--> ([^:]+):(\d+):\d+")
TIMEOUT = re.compile(r"^test (\S+) has been running for over \d+ seconds")


def escape_data(s):
    return s.replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")


def escape_prop(s):
    return escape_data(s).replace(":", "%3A").replace(",", "%2C")


def annotate(title, message, file=None, line=None):
    props = []
    if file:
        props.append("file=" + escape_prop(file.replace("\\", "/")))
    if line:
        props.append("line=" + str(line))
    props.append("title=" + escape_prop(title))
    message = message.strip()[:MAX_MESSAGE] or title
    return "::error " + ",".join(props) + "::" + escape_data(message)


def failures(lines):
    """(test name, file, line, message) for each `---- name stdout ----` block."""
    out = []
    i = 0
    while i < len(lines):
        m = STDOUT_HEADER.match(lines[i])
        if not m:
            i += 1
            continue
        name, body = m.group(1), []
        i += 1
        while i < len(lines) and not STDOUT_HEADER.match(lines[i]) and lines[i] != "failures:":
            body.append(lines[i])
            i += 1
        file = line = None
        for j, b in enumerate(body):
            p = PANIC.match(b)
            if p:
                file, line = p.group(1), int(p.group(2))
                # The panic line and what follows it is the useful part.
                body = body[j:]
                break
        body = [b for b in body if not b.startswith("note: run with `RUST_BACKTRACE")]
        out.append((name, file, line, "\n".join(body[:MAX_LINES])))
    return out


def compile_errors(lines):
    """(message, file, line) for each compiler error."""
    out = []
    for i, l in enumerate(lines):
        m = COMPILE_ERROR.match(l)
        if not m or m.group(2).startswith(("could not compile", "test failed", "aborting")):
            continue
        file = line = None
        for nxt in lines[i + 1 : i + 4]:
            at = COMPILE_AT.match(nxt)
            if at:
                file, line = at.group(1), int(at.group(2))
                break
        out.append((l, file, line, "\n".join(lines[i : i + 12])))
    return out


def main(path):
    with open(path, encoding="utf-8", errors="replace") as f:
        lines = [ANSI.sub("", l.rstrip("\r\n")) for l in f]
    notes = []
    failed = failures(lines)
    for name, file, line, message in failed:
        notes.append(annotate(f"Test failed: {name}", message, file, line))
    errors = [] if failed else compile_errors(lines)
    for title, file, line, message in errors:
        notes.append(annotate(title, message, file, line))
    hung = [m.group(1) for l in lines for m in [TIMEOUT.match(l)] if m]
    totals = [m for l in lines for m in [RESULT.match(l)] if m]
    summary = []
    if failed:
        summary.append(f"{len(failed)} failed test(s): " + ", ".join(n for n, *_ in failed))
    if hung:
        summary.append("still running over 60 s: " + ", ".join(hung))
    if totals:
        summary.append("; ".join(f"{m.group(2)} failed, {m.group(1)} passed" for m in totals))
    if errors:
        summary.append(f"Did not compile: {len(errors)} error(s)")
    if not failed and not errors:
        # A crash, an abort or a hang: the end of the output says most.
        tail = [l for l in lines if l.strip()][-MAX_LINES:]
        summary.append("No failing test found in the output; its last lines:\n" + "\n".join(tail))
    for n in notes[:MAX_ANNOTATIONS]:
        print(n)
    if len(notes) > MAX_ANNOTATIONS:
        summary.append(f"({len(notes) - MAX_ANNOTATIONS} more not annotated)")
    print(annotate("Tests failed", "\n".join(summary)))


if __name__ == "__main__":
    main(sys.argv[1])
