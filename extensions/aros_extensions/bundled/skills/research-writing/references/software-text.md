# Text that ships with software

A README, the documentation, docstrings and comments, the messages a program
prints, commit and change notes. Their reader has the repository and none of
the conversation: a user who wants to run the code, a maintainer who must
change it, or you in six months.

## README

Write it in the order a new user needs:

1. **What it is**, in two sentences, in the user's terms: what goes in, what
   comes out, what it is for.
2. **The shortest working use**: how to install or import it, one command or a
   few lines of code, and the output to expect.
3. **What it needs**: language version, dependencies, data, hardware.
4. **The interface**: each public function or command with its parameters
   (meaning, unit, default, allowed range), what it returns and what it raises.
5. **How it works**, as far as a user needs in order to choose settings and
   trust the result: the method, with its formula where the formula is the
   method.
6. **Limits**: what it does not handle, and what happens then.
7. **How to run its tests.**

- Give commands the reader can run on their own machine: `python -m unittest
  discover -s tests`, not the path of the interpreter on the machine where the
  code was written. Include a deployment-specific path only when the reader
  needs that actual location.
- Describe the present state of the code. Scripts, notes and numbers that only
  served development need not crowd the quick start. Retain useful research
  records and development tools in their appropriate locations.
- Every statement about behaviour is true of the code as it is now. Example
  output is copied from a real run.
- Do not grade your own work: no "robust", "comprehensive", "production-ready".
  Say what was run and what it showed.
- One language throughout, the one the user asked for; names in code stay as
  they are.

## Docstrings and comments

Document public interfaces where names and types leave information unstated:
parameter meaning, units, conditions, results and errors. Add an example when
it makes a non-obvious call clear. Avoid repeating the signature in prose.

A comment gives what the code cannot: the reason for a choice that is not
obvious, where a formula comes from, the condition under which this would
break. It does not repeat what the next line does, tell the history of edits,
or refer to the task or the conversation ("as requested", "fix after step 3").

## Messages the program prints

- **An error** says what failed and what would make the request usable. Include
  an offending value only when it helps and does not expose credentials or
  another user's data.
- **Output** a person reads gives each number a label and a unit, one fact per
  line, and no chatter about progress unless asked for.
- **A log line** carries what someone searching the log will need: what
  happened, to which object, with which value.

## Commit and change notes

The subject line says what changes for a user of the code, in the imperative,
in about seventy characters. The body says why, and what a reader of the diff
could not see: the behaviour before and after, and what was deliberately left
alone. It is not the story of how the work went.

A change note describes the changed behavior and any action the user needs.
Include only details that help someone use or assess that change.

## Pairs

These show the difference; do not reuse their wording.

README, first lines
- Before: "This repository contains the implementation completed in the second
  step. All 30 tests are green under /usr/bin/python3."
- After: "sgolay smooths evenly sampled noisy data with a Savitzky-Golay
  filter and estimates its first derivative. It needs only NumPy."

Comment
- Before: `# changed after review: use pinv instead of lstsq`
- After: `# pinv returns every row of the least-squares solution at once;`
  `# row d, times d!, is the kernel for the d-th derivative.`

Error message
- Before: `ValueError("invalid parameter")`
- After: `ValueError("window_length must be an odd integer greater than`
  `polyorder; got window_length=8, polyorder=3")`
- 改前：`ValueError("参数错误")`
- 改后：`ValueError("window_length 必须是大于 polyorder 的奇数，收到`
  `window_length=8、polyorder=3")`

Commit
- Before: "fix stuff after the tests failed"
- After: "Reject even window lengths" with the body "An even window has no
  centre sample, so the kernel was shifted by half a sample without notice.
  Raise ValueError instead."
