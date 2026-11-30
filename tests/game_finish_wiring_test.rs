//! A new personal best reaches the peers only if every way to end a game goes
//! through `services::game_finish` (ADR-023). The app ends its games through
//! the FFI functions, which read process-wide statics and cannot be called
//! from a test: these checks read the sources instead. An FFI finish function
//! that saves the score on its own, or forgets to hand over the `AppState`,
//! fails here.
//!
//! Production code only: each file is cut at its test module, and comment
//! lines are ignored.

use std::path::Path;

fn production_code(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src")
        .join(relative);
    let source = std::fs::read_to_string(&path).expect("read source");
    let production = match source.find("#[cfg(test)]\nmod ") {
        Some(start) => &source[..start],
        None => source.as_str(),
    };
    production
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The arguments of each `game_finish::finish_*` call in `source`, up to the
/// `.await` that ends it.
fn game_finish_calls(source: &str) -> Vec<&str> {
    source
        .split("game_finish::finish_")
        .skip(1)
        .map(|rest| rest.split(".await").next().unwrap_or(rest))
        .collect()
}

#[test]
fn ffi_finish_functions_end_the_game_through_game_finish_with_the_app_state() {
    let ffi = production_code("api/frb/games.rs");

    let calls = game_finish_calls(&ffi);
    assert_eq!(
        calls.len(),
        3,
        "memory_game_finish, puzzle_finish and hangman_finish each end the game through game_finish"
    );
    for call in calls {
        assert!(
            call.contains("global_app_state()"),
            "without the AppState the record is saved but never sent: finish_{call}"
        );
    }
    assert_eq!(
        ffi.matches("::service::finish_game(").count(),
        0,
        "an FFI function saves a score without announcing a record"
    );
}

#[test]
fn http_finish_routes_end_the_game_through_game_finish_with_the_app_state() {
    for module in ["memory_game", "sliding_puzzle", "hangman"] {
        let handlers = production_code(&format!("modules/{module}/handlers.rs"));

        let calls = game_finish_calls(&handlers);
        assert_eq!(calls.len(), 1, "{module}: one finish route");
        assert!(
            calls[0].contains("Some(&state)"),
            "{module}: the route hands its AppState over"
        );
        assert_eq!(
            handlers.matches("service::finish_game(").count(),
            0,
            "{module}: the route saves a score without announcing a record"
        );
    }
}
