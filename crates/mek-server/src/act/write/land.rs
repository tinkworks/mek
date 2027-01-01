//! Landing a stack as the signed-in person: what `mek pr land` does (docs/stacks.md), from the app.
//!
//! Every layer up to the one asked for lands, bottom first, or none: the stack is read and judged again, and must be
//! the one the person saw. Then each is squashed in at the head they saw, and the next is moved onto the branch.
//! Nothing is pushed, so no check runs again. One landing at a time in a repository.

use super::{Act, Arrived, PullPath, begin, unanswered, why};
use crate::act::{ActApi, AdminEmail, SameOrigin, refuse};
use crate::pulls_api;
use crate::read_api::no_store;
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::{Extension, Json};
use mek_core::clock::lock;
use mek_core::retry::Sleeper as _;
use mek_github::person::PersonError;
use mek_ux::landing::{self, Ready};
use mek_ux::wire;
use std::sync::Arc;
use std::time::Duration;

/// How often a layer is asked to merge while GitHub hasn't finished looking at it after a move, and how long apart.
const TRIES: usize = 5;
const PAUSE: Duration = Duration::from_secs(3);

/// The one landing a repository has at a time; over when it is dropped.
struct Turn {
    api: Arc<ActApi>,
    repository: String,
}

impl Turn {
    fn take(api: &Arc<ActApi>, repository: String) -> Option<Turn> {
        lock(&api.landing).insert(repository.clone()).then(|| Turn { api: api.clone(), repository })
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        lock(&self.api.landing).remove(&self.repository);
    }
}

fn conflict(code: &'static str, message: &str) -> Response {
    tracing::info!(code, message, "a stack may not land");
    refuse(StatusCode::CONFLICT, code, message)
}

fn moved() -> Response {
    conflict(wire::STACK_MOVED, "the stack isn't the one you looked at: look at it again")
}

pub(crate) async fn land(
    AdminEmail(email): AdminEmail,
    _: SameOrigin,
    Extension(arrived): Extension<Arrived>,
    State(state): State<AppState>,
    Path(path): Path<PullPath>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let (act, asked) = match begin::<wire::LandStack>(&state, arrived, &email, &path, &headers, body).await {
        Ok(begun) => begun,
        Err(response) => return response,
    };
    let Some(turn) = Turn::take(&act.api, act.repository.to_string()) else {
        return conflict(wire::STACK_LANDING, "mek is still landing a stack of this repository: refresh to see how far it is");
    };
    let going = || no_store(Json(wire::Landed { going: true, ..wire::Landed::default() }));
    act.run_or(going, async move |act| {
        let _turn = turn;
        let landed = match act.judged(&asked).await {
            Ok(steps) => act.land(&asked.into, &steps).await,
            Err(refused) => Err(refused),
        };
        landed.map(|landed| no_store(Json(landed))).inspect_err(|refused| {
            // The caller may have been answered by then.
            tracing::warn!(repository = %act.repository, number = act.number, status = %refused.status(), "a stack's landing was refused");
        })
    })
    .await
}

/// One layer to land.
struct Step {
    number: u64,
    head: String,
    /// The branch it is on, when that is the layer below's: it is moved first.
    from: Option<String>,
    /// The commit's text; `None` for the top layer, whose text is GitHub's own.
    message: Option<String>,
}

/// Why a layer stopped the landing.
enum Stop {
    /// It may not land where it is now.
    Held(&'static str),
    /// Before its merge was asked for.
    Before(PersonError),
    Merging(PersonError),
}

impl Stop {
    fn said(&self) -> String {
        let (Stop::Before(error) | Stop::Merging(error)) = self else {
            return if let Stop::Held(why) = self { (*why).to_owned() } else { String::new() };
        };
        match error {
            PersonError::Refused { message, .. } if !message.is_empty() => format!("GitHub refused: {message}"),
            PersonError::Refused { .. } => "GitHub refused".to_owned(),
            PersonError::SignedOut => "GitHub ended this sign-in".to_owned(),
            PersonError::Limited(_) => "GitHub asks you to wait".to_owned(),
            _ if matches!(self, Stop::Before(_)) => "GitHub didn't answer before its merge, which wasn't asked for".to_owned(),
            _ => "GitHub didn't answer, so it may have landed".to_owned(),
        }
    }

    /// The answer when nothing was done before it.
    fn response(self, number: u64) -> Response {
        match self {
            Stop::Held(why) => conflict(wire::STACK_HELD, &format!("gh-{number}: {why}")),
            Stop::Before(error) => why(error, false),
            Stop::Merging(error) => why(error, true),
        }
    }
}

impl Act {
    /// The landings of every layer up to this pull request, if the stack is the one `asked` names and every one of
    /// them may land. It changes nothing.
    async fn judged(&self, asked: &wire::LandStack) -> Result<Vec<Step>, Response> {
        let repository = self.repository.to_string();
        // Read anew: what is kept may be older than what the person saw.
        self.reads.forget(&self.repository);
        let stack = self.reads.stack(&repository, self.number).await.map_err(|refused| pulls_api::why(&refused))?;
        let shown = &stack.shown;
        if let Some(hold) = &shown.hold {
            return Err(conflict(wire::STACK_HELD, hold));
        }
        let end = shown.layers.iter().position(|layer| layer.number == self.number).ok_or_else(moved)?;
        let layers = shown.layers.get(..=end).unwrap_or_default();
        let seen = asked.layers.iter().map(|layer| (layer.number, layer.head.as_str()));
        if asked.into != shown.into || !seen.eq(layers.iter().map(|layer| (layer.number, layer.head.as_str()))) {
            return Err(moved());
        }
        let held: Vec<String> =
            layers.iter().filter_map(|layer| layer.hold.as_ref().map(|hold| format!("gh-{}: {hold}", layer.number))).collect();
        if !held.is_empty() {
            return Err(conflict(wire::STACK_HELD, &held.join("; ")));
        }
        let allowed = self.api.person.merge_methods(&self.repository, &self.signed.token).await.map_err(|error| why(error, false))?;
        if allowed.squash != Some(true) {
            let message = "the repository doesn't let you squash, which is how a stack lands";
            return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, wire::MERGE_METHOD_REFUSED, message));
        }
        let next = layers.iter().skip(1).map(|layer| Some(layer.number)).chain([None]);
        let steps = layers.iter().zip(&stack.bodies).zip(next).map(|((layer, body), next)| Step {
            number: layer.number,
            head: layer.head.clone(),
            from: (layer.base != shown.into).then(|| layer.base.clone()),
            message: next.map(|next| landing::message(body, next)),
        });
        Ok(steps.collect())
    }

    /// Lands `steps` on `into`, and stops at the first that doesn't. An error says nothing was done, or that nobody
    /// knows whether the first layer landed.
    async fn land(&self, into: &str, steps: &[Step]) -> Result<wire::Landed, Response> {
        let mut landed = wire::Landed::default();
        for step in steps {
            let stop = match self.land_one(into, step).await {
                Ok(commit) => {
                    landed.layers.push(wire::LandedLayer { number: step.number, commit });
                    // The stack is read while it lands: what is kept is no longer so.
                    self.reads.forget(&self.repository);
                    continue;
                }
                Err(stop) => stop,
            };
            if landed.layers.is_empty() && step.from.is_none() {
                return Err(stop.response(step.number));
            }
            // The layers that landed skipped main's workflows for a next one that didn't come.
            tracing::warn!(why = stop.said(), number = step.number, landed = landed.layers.len(), "a stack's landing stopped");
            landed.stopped = Some(format!(
                "gh-{} didn't land: {}. Look at it: it may be on {into} now. The layers above it are as they were. {into}'s workflows \
                 skipped what landed: the next push to {into} checks it.",
                step.number,
                stop.said()
            ));
            break;
        }
        Ok(landed)
    }

    /// Moves a layer onto `into` if it isn't there, and squashes it in if GitHub would merge it there. What was done is
    /// in the action log.
    async fn land_one(&self, into: &str, step: &Step) -> Result<String, Stop> {
        let (person, token) = (&self.api.person, &self.signed.token);
        if let Some(from) = &step.from {
            let undo = format!("move it back onto {from} on GitHub");
            let moved = person.retarget(&self.repository, step.number, into, token).await;
            match &moved {
                Ok(()) => self.record_of(step.number, "pull.retarget", &undo).await,
                Err(error) if unanswered(error) => self.record_of(step.number, "pull.retarget.unknown", &undo).await,
                Err(_) => {}
            }
            moved.map_err(Stop::Before)?;
        }
        let mut tries = 1;
        loop {
            // `into`'s rules count only now that the layer is there, and GitHub's merge lets a person who may bypass them
            // through: so it is read before every try, and lands only when GitHub says it may.
            let now = person.pull(&self.repository, step.number, token).await.map_err(Stop::Before)?;
            if now.head != step.head || now.base != into {
                return Err(Stop::Held("it has new commits or is on another branch since mek judged it"));
            }
            match now.ready {
                Ready::No(why) => return Err(Stop::Held(why)),
                Ready::Wait if tries >= TRIES => return Err(Stop::Held("GitHub hasn't said whether it may be merged")),
                Ready::Wait => {}
                Ready::Yes => {
                    let message = step.message.as_deref();
                    match person.merge(&self.repository, step.number, &step.head, "squash", message, token).await {
                        Ok(commit) => {
                            self.record_of(step.number, "pull.merge", &format!("revert {commit} on GitHub")).await;
                            return Ok(commit);
                        }
                        // GitHub answers 405 while it hasn't looked at a pull request that was just moved.
                        Err(PersonError::Refused { status: StatusCode::METHOD_NOT_ALLOWED, .. })
                            if step.from.is_some() && tries < TRIES => {}
                        Err(error) => {
                            if unanswered(&error) {
                                self.record_of(step.number, "pull.merge.unknown", "look on GitHub: it may not have happened").await;
                            }
                            return Err(Stop::Merging(error));
                        }
                    }
                }
            }
            tries = tries.saturating_add(1);
            mek_client::TokioSleeper.sleep(PAUSE).await;
        }
    }
}
