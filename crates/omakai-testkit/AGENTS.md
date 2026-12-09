# omakai-testkit

Helpers shared by the tests of the other crates. A dev-dependency only: nothing that ships may depend on it.

- `write_executable` is how a test creates a stub script that it, or the code under test, will run. Do not use `std::fs::write` plus `set_permissions` for that: tests run on threads of one process, and a thread that starts a program while another has the script open for writing makes the script fail to start with "Text file busy". The comment in `src/lib.rs` has the details.
- A stub that writes a file the test reads must be waited for by content, not by the file existing: the shell creates the file before it writes to it.
- Keep this crate free of dependencies on the other crates, so any of them can use it.

Test: `cargo test -p omakai-testkit`.
