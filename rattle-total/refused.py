"""Breaks the parser in one place at a time, and checks that Rattle then refuses to build it.

Usage: refused.py WORKSPACE [WORD]

WORKSPACE is Rattle's Bazel workspace, where `evtx_total` links to this folder. With WORD, it only does the breaks whose
description has that word. It uses the folder `evtx_refused` there, which it makes and removes, and leaves everything
that Rattle said in `/tmp/refused.txt`.
"""

import pathlib
import re
import shutil
import subprocess
import sys

HERE = pathlib.Path(__file__).resolve().parent

# What is wrong, the crate, the file, the right code and the wrong one
BROKEN = [
    ("a read past the end by one byte", "evtx", "bytes.rt",
     "if self.data.len() - start < len {", "if self.data.len() - start + 1 < len {"),
    ("a vector test that takes the byte 0x80 for ASCII", "evtx", "text.rt",
     "low.simd_ge(u8x16::splat(0x80))", "low.simd_ge(u8x16::splat(0x81))"),
    ("a vector path that forgets to escape a backslash in JSON", "evtx", "text.rt",
     "Mode::Json => [b'\"', b'\\\\', ", "Mode::Json => [b'\"', b'\"', "),
    ("a JSON object that is never closed", "evtx", "json.rt",
     "    record.close();\n", ""),
    ("a parse error that nobody handles", "dump", "input.rt",
     "            error.expected();\n            report(&message);", "            report(&message);"),
    ("a lock taken twice", "evtx", "batch.rt",
     "        guard.jobs = rest;\n        guard.unlock();\n",
     "        guard.jobs = rest;\n        queue.lock().unlock();\n        guard.unlock();\n"),
    ("a lock that isn't given back", "evtx", "batch.rt",
     "            guard.unlock();\n            return;", "            std::mem::forget(guard);\n            return;"),
    ("a recursion that doesn't get smaller", "evtx", "text.rt",
     "        hex_digits(out, value / 16);", "        hex_digits(out, value);"),
    ("a file opened for writing too", "dump", "input.rt",
     "const READ_ONLY: u32 = 0x8_0100;", "const READ_ONLY: u32 = 0x8_0102;"),
    ("another file than the one that was named", "dump", "input.rt",
     "linux::openat(CURRENT_DIRECTORY, path, ", 'linux::openat(CURRENT_DIRECTORY, b"/etc/passwd\\0", '),
    ("output to a descriptor that isn't the program's own", "dump", "output.rt",
     "pub const OUTPUT: u32 = 1;", "pub const OUTPUT: u32 = 3;"),
]


def reason(output, number):
    """The first error in this copy, with the goals or the types that it is about."""
    errors = re.split(r"^error: ", output, flags=re.M)[1:]
    mine = [error for error in errors if re.match(rf".*\n\s+--> evtx_refused/b{number}/", error)]
    if not mine:
        return None
    lines = [mine[0].splitlines()[0]]
    if goals := re.findall(r"^    goal (\S+?),", mine[0], re.M):
        lines.append("unproved: " + ", ".join(goals))
    if found := re.search(r"^ +(and the other has .* \(found\))$", mine[0], re.M):
        lines.append(found[1])
    return "\n    ".join(line[:200] for line in lines)


def main():
    workspace = pathlib.Path(sys.argv[1])
    word = sys.argv[2] if len(sys.argv) > 2 else ""
    broken = [entry for entry in BROKEN if word in entry[0]]
    folder = workspace / "evtx_refused"
    folder.mkdir()
    try:
        targets = []
        for number, (_, crate, file, right, wrong) in enumerate(broken):
            copy = folder / f"b{number}"
            shutil.copytree(HERE / crate, copy)
            source = copy / "src" / file
            text = source.read_text()
            if text.count(right) != 1:
                sys.exit(f"{file} has {text.count(right)} of the code to break: {right!r}")
            source.write_text(text.replace(right, wrong))
            targets.append(f"//evtx_refused/b{number}:{crate}")
        run = subprocess.run(["bazel", "build", "--keep_going", *targets], cwd=workspace, text=True,
                             stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    finally:
        shutil.rmtree(folder)
    pathlib.Path("/tmp/refused.txt").write_text(run.stdout)

    built = 0
    for number, (what, *_) in enumerate(broken):
        why = reason(run.stdout, number)
        built += why is None
        print(f"refused: {what}\n    {why}" if why else f"NOT REFUSED: {what}")
    sys.exit(built > 0)


main()
