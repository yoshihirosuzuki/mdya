fn main() -> std::process::ExitCode {
    // SAFETY: no other thread is running yet: `main` starts none before it.
    unsafe { mdya::gateway::run() }
}

// Temporary: a compile error, to check that `ci-gate` fails.
fn ci_gate_check() -> u32 {
    "not a number"
}
