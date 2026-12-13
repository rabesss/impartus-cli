# Staged Rust rollout

This is a library-first rollout. The existing Go CLI, Bun UI, and release
artifacts remain unchanged. The consolidated prototype in #359 is an
integration reference, not an additional merge target.

1. **Root Rust CI (#357).** Keep the root checks independent of the GUI
   workspace. The CI-only branch can skip Cargo because it has no manifest.
2. **Headless core (#362).** Land the root workspace, core library and
   fixture tests together. Run `cargo fmt --all --check`,
   `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`,
   and `cargo test --workspace --all-features --locked` on a checkout that
   actually contains the workspace.
3. **CLI and GUI.** Review each against the landed core. The Rune GUI imports
   the core directly, not the CLI server; keep its separate workspace,
   dependency patches, workflow and visible-control tests with that slice.
   Use the explicit Rust binary path for future smoke tests: the Go and Rust
   CLI binaries share the name `impartus` and the existing release still ships
   Go and Bun.

Compare each replacement with its corresponding older draft before retiring
it. The separate pure-helper extraction in #358 is optional follow-up work,
not part of #359 or this core slice. Keep the phase issues open until their
own acceptance criteria are met.
