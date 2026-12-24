# The EVTX parser, written around Rattle's features

This is `evtx_dump FILE` again, rewritten to use what [Rattle](https://github.com/anthropics/rattle) has and Rust doesn't: contracts, written specifications, invariants that the compiler checks, linear types, and claims about system calls. It is an experiment for curiosity, and isn't meant to be merged. The first port, in [`rattle/`](../rattle), is plain Rust source that Rattle also builds, and uses almost none of this.

It prints the same bytes as the Rust `evtx_dump` on every log that was tried. It is also much slower on a large log, by 5 to 7 times on one core. [Speed](#speed-size-and-memory) says why.

## What is proved

The proof checker accepts these for every file, every command line and every order of the threads:

1. **The parser always ends and never panics.** That covers every function of `evtx/`, so there is no index out of range, no overflow and no endless loop. The program around it, `dump/`, never panics either.
2. **The program opens only a file that you name, and only to read it.** It writes to standard output and standard error, and nowhere else.
3. **Text, numbers and dates are written as the rules in [`evtx/specs/`](evtx/specs) say,** down to the byte. That covers UTF-16, the escapes of XML and JSON, Windows-1252, GUIDs, hexadecimal and decimal numbers, FILETIME and SYSTEMTIME.
4. **An object in the JSON never has the same key twice.**
5. **The function that shares the work between threads returns,** so its threads can't deadlock. This assumes that Linux lets each thread run.

It has no undefined behavior, like every proved Rattle program. No axiom was needed, and the three `unsafe` blocks are proved to be sound.

### What isn't proved

- **That the whole output is right.** Only the pieces under 3 and 4 have a written rule. That the pieces are put together as `evtx_dump` does is only tested.
- **How floating-point numbers are written.** They are only tested.
- **That it never runs out of stack or memory.** Rattle can't rule out a full stack. The parser limits its depth, its nodes and its output, but no proof says that these limits are enough.
- **That the program ends.** The parser does, but a read or a write can block forever, so Rattle doesn't let a function that does IO promise it. For the same reason, 5 is a promise of one function and not of the whole program.
- **The runtime's own system calls.** Rattle's runtime maps memory and starts threads, and 2 leaves those out.

All of it also rests on parts of Rattle that nobody has proved, which [its threat model](https://github.com/anthropics/rattle/blob/main/rattle/docs/THREAT_MODEL.md) lists.

## The features, one at a time

### A whole crate that can't panic or hang

One line in [`evtx/src/lib.rt`](evtx/src/lib.rt) asks for it:

```rust
#![total]
```

From then on, each index, each subtraction, each loop and each recursion needs a reason, and most of the reasons are found without help. The parser has a check wherever the file could be wrong, because without the check it doesn't build.

### An invariant that is part of a type

A `Cursor` reads through some bytes. Its third field exists only in the proof, and takes no room in the program:

```rust
pub struct Cursor<'a> {
    data: &'a [u8],
    at: usize,
    ghost in_bounds: { at ≤ length data.now },
}
```

Every function that makes or moves a cursor has to keep this true. So `take` can subtract without a check, and its contract tells the callers how far the cursor went:

```rust
pub fn take(&mut self, len: usize) -> Res<&'a [u8]>
    ensures bytes { (bytes : _) → result ≡ Ok bytes → length bytes.now ≡ len }
    ensures forward { self.new.data ≡ self.old.data × self.old.at ≤ self.new.at }
    ensures moved { (bytes : _) → result ≡ Ok bytes → self.new.at ≡ self.old.at + len }
{
    let start = self.at;
    if self.data.len() - start < len {
        return fail("truncated", start);
    }
    self.at = start + len;
    Ok(&self.data[start..start + len])
}
```

### Rules that are written apart from the code

[`evtx/specs/Time.antt`](evtx/specs/Time.antt) says what a date is, in the way that a person would check it. A day has a year, a month and a day of the month if the days before them add up:

```
is_leap year = eqb (year % 4) 0 && (not (eqb (year % 100) 0) || eqb (year % 400) 0)

IsDate days year month day =
    (1 ≤ month × month ≤ 12) × (1 ≤ day × day ≤ days_in_month year month)
    × (days ≡ days_before_year year + days_before_month year month + (day - 1))
```

The code in [`time.rt`](evtx/src/time.rt) gets there with divisions by 146,097 and 1,461, and one line ties the two together:

```rust
pub fn of_filetime(filetime: u64) -> Time
    ensures { specs.IsFileTime filetime result }
```

[`evtx/specs/Text.antt`](evtx/specs/Text.antt) does the same for text. `specs.text mode bytes` is what a UTF-16 string has to be written as.

### SIMD, with `unsafe` that is proved

[`text.rt`](evtx/src/text.rt) looks at 16 characters at once, and copies those that need no change. The function that does so promises that this gives the same text as the rules above, one character at a time:

```rust
fn put_block(out: &mut String, bytes: &[u8], mode: Mode) -> usize
    requires { 16 ≤ length bytes.now }
    ensures fits { result * 2 ≤ length bytes.now }
    ensures text { out.new ++ specs.text mode (drop (result * 2) bytes.now) ≡ out.old ++ specs.text mode bytes.now }
```

It ends in this:

```rust
// SAFETY: each of the characters is below 0x80.
out.push_str(unsafe { str::from_utf8_unchecked(&text[..count]) });
```

In Rust the comment is all there is. Here, `from_utf8_unchecked` requires a proof that the bytes are UTF-8, and [`proofs/Blocks.antt`](evtx/proofs/Blocks.antt) has it.

### Types that can't be forgotten

A type without `Drop` is linear in Rattle: a program that loses such a value doesn't build. The JSON writer in [`object.rt`](evtx/src/object.rt) is made of them. A `Slot` stands for one value that is due, and only writing that value uses it up:

```rust
pub fn member(&mut self, name: &Rc<String>) -> Res<Slot<'_>>
pub fn object(self) -> Object<'a>     // of a Slot: writes `{`
pub fn close(self)                    // of an Object: writes `}`
```

So a key can't be left without a value, nor a brace without its other one, even where a broken record is given up halfway. The error type is linear as well, so no error can be dropped by accident: it is reported, or the code says that it was expected.

### Keys that are proved new

EVTX records can have many elements of one name, which become `Data`, `Data_1`, `Data_2` and so on in the JSON. A log could also have an element that is really called `Data_1`. [`keys.rt`](evtx/src/keys.rt) promises that this doesn't matter:

```rust
pub fn next(&mut self, name: &Rc<String>) -> Res<Rc<String>>
    ensures is_new { (key : _) → result ≡ Ok key → specs.has_key self.old key ≡ false }
    ensures is_there { (key : _) → result ≡ Ok key → specs.has_key self.new key ≡ true }
```

### A lock that can't deadlock

The threads take chunks from a queue behind a `Mutex<_, Leveled>`. Such a lock has a level, and a thread may only take one that is below those that it holds. That is what the condition on [`batch.rt`](evtx/src/batch.rt)'s `work` says:

```rust
fn work(queue: &Mutex<Queue<'_>, Leveled>, format: Format, count: usize)
    total_if { specs.MayLock queue.now this-call.lock_limit }
```

Taking the lock twice, or keeping it, doesn't build.

### A claim about system calls

This is all of the program's promise about the outside, on `main` in [`main.rt`](dump/src/main.rt):

```rust
fn main() -> u8
    always io { specs.Own (specs.OnlyAsks this-call.inputs.arguments) io.log }
```

It holds after every system call that the program makes, and [`dump/specs/Lib.antt`](dump/specs/Lib.antt) says what it means. The three kinds of call that are allowed are these:

```
data IsAsked (arguments : List (List ℕ)) (call : Exchange) : Type 0 where
  opens : (path : List ℕ) → IsNamed arguments path → IsOpen path call → IsAsked arguments call
  moves : IsTransfer call → IsAsked arguments call
  counts : IsCount call → IsAsked arguments call
```

`IsOpen` has the exact flags, which are those for reading only. `IsNamed` says that the path is one of the arguments. `IsTransfer` is a read, or a write to descriptor 1 or 2. `IsCount` asks how many processors there are.

## Does the proof really refuse mistakes?

[`refused.py`](refused.py) breaks the source in one place at a time and builds it. Rattle refuses all eleven:

| What was broken | What Rattle says |
| --- | --- |
| `take` allows one byte too many | the index, the cursor's invariant and the length of the result are unproved |
| The SIMD test takes the byte 0x80 for ASCII | the proof of `count_plain` fails at the character 128 |
| The SIMD path forgets that JSON escapes a backslash | the result isn't what `specs.specials` says |
| A JSON object is never closed | "a value that can't be dropped is lost here" |
| An error is thrown away | "a value that can't be dropped is lost here" |
| The lock is taken twice | the lock's level is unproved |
| The lock is never given back | the guard still owes its release |
| A recursion doesn't get smaller | that it gets smaller is unproved |
| The file is opened for writing too | the flags should be `524544`, and are `524546` |
| It opens `/etc/passwd` | the path should be the argument, and is the bytes of `/etc/passwd` |
| It writes to descriptor 3 | `IsWrite 1` was promised |

## Is the output the same?

The proved program gives the same output and exit status as `evtx_dump` for all 37 logs in `samples/`, in both formats, on one thread and on four. It also does so for 1,000 logs that were damaged at random. `strace` shows one file opened, with `O_RDONLY`.

## Speed, size and memory

Measured on 2026-12-24 on a cloud machine with 4 cores, all programs in turns, as medians of 15 runs. The machine was busier than when the first port was measured, so compare the columns and not the two days. In a second run, the 31.5 MB log took 5.6 times as long as with `evtx_dump` for XML on one core and 6.9 times for JSONL.

| Log, format | Threads | Rust `evtx_dump` | First port | This one |
| --- | --- | --- | --- | --- |
| 31.5 MB, XML | 1 | 66.2 ms | 60.6 ms | 344.4 ms (5.2 times as long) |
| 31.5 MB, XML | 4 | 30.7 ms | 18.5 ms | 108.8 ms (3.5 times) |
| 31.5 MB, JSONL | 1 | 75.4 ms | 65.7 ms | 554.0 ms (7.3 times) |
| 31.5 MB, JSONL | 4 | 32.3 ms | 19.4 ms | 161.2 ms (5.0 times) |
| 4.2 MB, XML | 1 | 17.3 ms | 13.4 ms | 33.9 ms (2.0 times) |
| 4.2 MB, JSONL | 1 | 19.0 ms | 14.7 ms | 45.8 ms (2.4 times) |
| 1 MB, XML | 1 | 6.7 ms | 4.2 ms | 5.9 ms (0.9 times) |
| 1 MB, JSONL | 1 | 9.5 ms | 5.4 ms | 8.2 ms (0.9 times) |

**The proofs don't slow it down: they are gone when it runs. The design does.** The other two programs compile each template once, print records from that, and reuse what they wrote for the last record. This one builds a tree for each record and then walks it, because that was simpler to write rules for. A profile shows the time spread over building, filling and walking the tree. Compiled templates could be proved as well, but that is a second project.

| | Rust `evtx_dump` | First port | This one |
| --- | --- | --- | --- |
| Program, stripped | 4,223,376 bytes | 528,952 bytes | 321,304 bytes |
| Peak memory, 1 thread, 31.5 MB log | 6.0 MiB | 1.0 MiB | 1.1 MiB |
| Peak memory, 4 threads, 31.5 MB log | 11.0 MiB | 2.6 MiB | 11.0 MiB |

`evtx_dump` does much more than print a log, so its size isn't a fair comparison.

## What it took

| | Lines |
| --- | --- |
| Source, with its contracts | 4,202 |
| Rules, in `specs/` | 533 |
| Proofs, in `proofs/` | 1,085 |

Rattle turns the source into goals, and its `grind` tactic proves nearly all of them. The invariants of the loops are written by hand, and 81 goals needed a proof by hand. 76 of those are about the system calls, and are mostly one line each. The SIMD path was the hardest part, at about 280 lines.

## Building it

Link this folder into Rattle's Bazel workspace, so that its standard library isn't proved again:

```
ln -s "$PWD/rattle-total" WORKSPACE/evtx_total
cd WORKSPACE
bazel build //evtx_total/dump:dump             # proved
bazel build //evtx_total/dump:dump_unproved    # the same program without the proof of `dump/`
bazel-bin/evtx_total/dump/dump FILE [-o xml|jsonl] [-t THREADS]
```

It was built with Rattle at commit `3237c14`. `python3 refused.py WORKSPACE` runs the broken versions, which takes about two minutes.
