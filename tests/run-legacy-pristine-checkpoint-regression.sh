#!/usr/bin/env sh
set -eu

repo_root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$repo_root"
export ICED_TEST_BACKEND=tiny-skia

cargo test --locked --bin lbx-timer legacy_pristine_handoff_missing_from_newer_workspace_is_skipped_without_losing_history -- --test-threads=1
cargo test --locked --bin lbx-timer edited_legacy_handoff_conflict_is_logged_once_and_recovers_when_remote_contains_it -- --test-threads=1
cargo test --locked --bin lbx-timer legacy_pristine_handoff_with_pending_outbox_is_kept_for_review -- --test-threads=1
cargo test --locked --bin lbx-timer parallel_and_linked_legacy_handoffs_are_kept_when_missing_from_newer_workspace -- --test-threads=1
cargo test --locked --test sync pristine_placeholder_requires_the_exact_fresh_timer_shape -- --test-threads=1
