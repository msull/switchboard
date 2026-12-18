#!/bin/sh
# From a scratch copy of the tree at 7cd3868f with ui.rs.patch applied to tests/ui.rs.
# SPIKE_PAUSE_MS sleeps before the last of the READ_LONG steps; SPIKE_CAUSES prints delay and repaint causes.
for ms in 0 1200; do for i in 1 2 3 4 5; do
  SPIKE_CAUSES=1 SPIKE_PAUSE_MS=$ms cargo test --locked --test ui a_landing_asks -- --nocapture 2>&1 | grep -E "last-step|after|panicked|settled|test result"
done; done
