"""countable.py PROGRAM COPY: a copy of a Rattle program that valgrind can run.

A Rattle program asks Linux at its start how far the stack can grow. Valgrind answers that it can't, and the program
stops. In the copy it takes the first answer. Nothing else changes, so the copy is good for counting instructions.
"""
import os, re, sys
data = bytearray(open(sys.argv[1], "rb").read())
found = [m.start() for m in re.finditer(rb"\x0f\x05\x48.{1,2}\xea\xff?\xff?\xff?\x0f\x84", bytes(data), re.S)]
assert len(found) == 1, found
at = data.index(b"\x0f\x84", found[0])
data[at:at + 2] = b"\x90\xe9"
open(sys.argv[2], "wb").write(data)
os.chmod(sys.argv[2], 0o755)
