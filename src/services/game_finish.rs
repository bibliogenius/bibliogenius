//! End of a game: save the score and, when it beats the personal best, send
//! the local stats to the accepted peers in the background (ADR-023).
//!
//! The HTTP finish routes and the FFI finish functions both end a game
//! through here, so a new record is announced the same way on either path.

use tokio::task::JoinHandle;

use crate::domain::DomainError;
use crate::infrastructure::AppState;
use crate::modules::hangman::domain::{HangmanRepository, HangmanResult, HangmanScore};
use crate::modules::memory_game::domain::{
    MemoryGameRepository, MemoryGameResult, MemoryGameScore,
};
use crate::modules::sliding_puzzle::domain::{PuzzleResult, PuzzleScore, SlidingPuzzleRepository};
use crate::utils::leaderboard_relay::notify_peers_of_stats_push;

/// A saved game, with the background send its score started, if any.
pub struct FinishedGame<S> {
    pub score: S,
    /// The stats push to the peers, running in the background. `None` when
    /// the score is not a new personal best, or when no `AppState` was given.
    /// Callers drop it; tests await it.
    pub stats_push: Option<JoinHandle<()>>,
}

/// Start the stats push when `new_score` beats `old_best` (ADR-023). A first
/// score counts as a record. Never awaited here: the end of the game must not
/// wait for the relay.
fn push_stats_if_new_best(
    state: Option<&AppState>,
    old_best: Option<f64>,
    new_score: f64,
) -> Option<JoinHandle<()>> {
    let state = state?;
    if !old_best.is_none_or(|old| new_score > old) {
        return None;
    }
    let state = state.clone();
    Some(tokio::spawn(async move {
        notify_peers_of_stats_push(&state).await;
    }))
}

/// Save a finished memory game and announce a new personal best to the peers.
///
/// `state` is `None` when the caller has no `AppState` yet (FFI call before
/// the server started): the score is saved, nothing is sent.
pub async fn finish_memory_game(
    repo: &dyn MemoryGameRepository,
    state: Option<&AppState>,
    result: MemoryGameResult,
) -> Result<FinishedGame<MemoryGameScore>, DomainError> {
    let old_best = repo.get_personal_best().await.unwrap_or(None);
    let score = crate::modules::memory_game::service::finish_game(repo, result).await?;
    let stats_push = push_stats_if_new_best(state, old_best, score.normalized_score);
    Ok(FinishedGame { score, stats_push })
}

/// Save a finished sliding puzzle and announce a new personal best to the
/// peers. See [`finish_memory_game`] for `state`.
pub async fn finish_sliding_puzzle(
    repo: &dyn SlidingPuzzleRepository,
    state: Option<&AppState>,
    result: PuzzleResult,
) -> Result<FinishedGame<PuzzleScore>, DomainError> {
    let old_best = repo.get_personal_best().await.unwrap_or(None);
    let score = crate::modules::sliding_puzzle::service::finish_game(repo, result).await?;
    let stats_push = push_stats_if_new_best(state, old_best, score.normalized_score);
    Ok(FinishedGame { score, stats_push })
}

/// Save a finished hangman game and announce a new personal best to the
/// peers. See [`finish_memory_game`] for `state`.
pub async fn finish_hangman(
    repo: &dyn HangmanRepository,
    state: Option<&AppState>,
    result: HangmanResult,
) -> Result<FinishedGame<HangmanScore>, DomainError> {
    let old_best = repo.get_personal_best().await.unwrap_or(None);
    let score = crate::modules::hangman::service::finish_game(repo, result).await?;
    let stats_push = push_stats_if_new_best(state, old_best, score.normalized_score);
    Ok(FinishedGame { score, stats_push })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::hangman::repository::SeaOrmHangmanRepository;
    use crate::modules::memory_game::repository::SeaOrmGameRepository;
    use crate::modules::sliding_puzzle::repository::SeaOrmPuzzleRepository;
    use crate::services::relay_test_support::{Pair, paired};

    /// Wait for the background send, and tell whether one was started.
    async fn sent<S>(finished: FinishedGame<S>) -> bool {
        match finished.stats_push {
            Some(push) => {
                push.await.expect("stats push task");
                true
            }
            None => false,
        }
    }

    /// The types of the messages Alice left in Bruno's mailbox.
    fn received_by_bruno(p: &Pair) -> Vec<String> {
        p.bruno
            .read_from(&p.hub, &p.alice, 0)
            .into_iter()
            .map(|m| m.message_type)
            .collect()
    }

    fn memory(elapsed_seconds: f64) -> MemoryGameResult {
        MemoryGameResult {
            difficulty: "easy".to_string(),
            elapsed_seconds,
            errors: 0,
            pairs_count: 6,
        }
    }

    fn puzzle(elapsed_seconds: f64, move_count: u32) -> PuzzleResult {
        PuzzleResult {
            difficulty: "easy".to_string(),
            grid_size: 3,
            elapsed_seconds,
            move_count,
            par_moves: 120,
        }
    }

    fn hangman(elapsed_seconds: f64) -> HangmanResult {
        HangmanResult {
            book_id: "book-1".to_string(),
            difficulty: "easy".to_string(),
            elapsed_seconds,
            errors: 0,
            hints_used: 0,
            won: true,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_memory_record_is_pushed_to_peers_and_a_lower_score_is_not() {
        let p = paired().await;
        let repo = SeaOrmGameRepository::new(p.alice.db.clone());
        let state = Some(&p.alice.state);

        let first = finish_memory_game(&repo, state, memory(40.0))
            .await
            .unwrap();
        assert!(sent(first).await, "a first score is a record");
        assert_eq!(p.hub.deposited(&p.bruno), 1);

        let lower = finish_memory_game(&repo, state, memory(50.0))
            .await
            .unwrap();
        assert!(!sent(lower).await, "a lower score is not announced");
        assert_eq!(p.hub.deposited(&p.bruno), 1);

        let better = finish_memory_game(&repo, state, memory(10.0))
            .await
            .unwrap();
        assert!(sent(better).await, "a beaten record is announced");
        assert_eq!(
            received_by_bruno(&p),
            ["public_stats_push", "public_stats_push"]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_puzzle_record_is_pushed_to_peers_and_a_lower_score_is_not() {
        let p = paired().await;
        let repo = SeaOrmPuzzleRepository::new(p.alice.db.clone());
        let state = Some(&p.alice.state);

        let first = finish_sliding_puzzle(&repo, state, puzzle(150.0, 80))
            .await
            .unwrap();
        assert!(sent(first).await, "a first score is a record");
        assert_eq!(p.hub.deposited(&p.bruno), 1);

        let lower = finish_sliding_puzzle(&repo, state, puzzle(200.0, 100))
            .await
            .unwrap();
        assert!(!sent(lower).await, "a lower score is not announced");
        assert_eq!(p.hub.deposited(&p.bruno), 1);

        let better = finish_sliding_puzzle(&repo, state, puzzle(60.0, 30))
            .await
            .unwrap();
        assert!(sent(better).await, "a beaten record is announced");
        assert_eq!(
            received_by_bruno(&p),
            ["public_stats_push", "public_stats_push"]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_hangman_record_is_pushed_to_peers_and_a_lower_score_is_not() {
        let p = paired().await;
        let repo = SeaOrmHangmanRepository::new(p.alice.db.clone());
        let state = Some(&p.alice.state);

        let first = finish_hangman(&repo, state, hangman(150.0)).await.unwrap();
        assert!(sent(first).await, "a first score is a record");
        assert_eq!(p.hub.deposited(&p.bruno), 1);

        let lower = finish_hangman(&repo, state, hangman(200.0)).await.unwrap();
        assert!(!sent(lower).await, "a lower score is not announced");
        assert_eq!(p.hub.deposited(&p.bruno), 1);

        let better = finish_hangman(&repo, state, hangman(30.0)).await.unwrap();
        assert!(sent(better).await, "a beaten record is announced");
        assert_eq!(
            received_by_bruno(&p),
            ["public_stats_push", "public_stats_push"]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn without_app_state_the_score_is_saved_and_nothing_is_sent() {
        let p = paired().await;
        let repo = SeaOrmGameRepository::new(p.alice.db.clone());

        let finished = finish_memory_game(&repo, None, memory(40.0)).await.unwrap();

        assert!(finished.stats_push.is_none());
        assert!(repo.get_personal_best().await.unwrap().is_some());
        assert_eq!(p.hub.deposited(&p.bruno), 0);
    }
}
