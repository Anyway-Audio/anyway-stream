// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Whether a PipeWire card may move PipeWire's graph to its rate under
//! match: "nothing else is running" (resampler-design §5.2).
//!
//! What PipeWire says of its nodes and settings is gathered by
//! [`SurveyReader`], fed the server's events in order, and judged by
//! [`evaluate`]. Both are pure, so built and tested everywhere; only the
//! thin reader that binds the server's objects ([`read`], and [`judge`]
//! around it: Linux with the `pipewire` feature) talks to PipeWire.
//! Nothing here writes to the server: it only binds and listens.

use std::collections::BTreeMap;

use crate::rules::MatchRefusal;

/// A node's state, as `Node::Info` gives it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeState {
    /// In error.
    Error,
    /// Being made.
    Creating,
    /// Suspended.
    Suspended,
    /// Idle.
    Idle,
    /// Running.
    Running,
}

/// A node as the survey saw it: its properties (from the registry, then
/// its `Node::Info`), and its state, if one came.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NodeSeen {
    /// Its properties, from the registry and then its info.
    pub props: BTreeMap<String, String>,
    /// Its state, if one came.
    pub state: Option<NodeState>,
}

/// What the survey saw of the whole server.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Survey {
    /// Every node, by its global id.
    pub nodes: BTreeMap<u32, NodeSeen>,
    /// The `settings` metadata's `clock.force-rate`, as given (0 or none:
    /// not forced).
    pub force_rate: Option<String>,
    /// The `settings` metadata was announced and could not be bound: the
    /// user's force cannot be known.
    pub settings_unread: bool,
}

impl Survey {
    /// Whether what was read of the server's settings can be judged:
    /// the user's force must be known, so a `settings` metadata that
    /// could not be bound, or a `clock.force-rate` that is not a number,
    /// fails closed (with why), as a node whose state never came does.
    pub fn readable(&self) -> Result<(), String> {
        if self.settings_unread {
            return Err("PipeWire's settings could not be read".into());
        }
        match self.force_rate.as_deref() {
            Some(text) if text.trim().parse::<u32>().is_err() => Err(format!(
                "PipeWire's clock.force-rate setting is not a rate ({text:?})"
            )),
            _ => Ok(()),
        }
    }
}

/// Paradiso's own nodes, left out of the survey: those of this process,
/// by `application.process.id` only. Never by name: the survey runs
/// before this process makes its node, so a node of the card's name is
/// another process's (the default names are shared), and its force
/// counts (R3-I1, bench B8).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Own {
    /// This process's id.
    pub pid: u32,
}

/// The node property that forces the graph's rate.
pub const FORCE_RATE: &str = "node.force-rate";

/// Whether the card may move the graph to its rate: yes, with what was
/// running and overridden by `--force-shared-rate` (empty without the
/// flag); or why not. `force_shared` is the flag.
///
/// What [`Survey::readable`] refuses is to be refused before this.
///
/// The rules, in order:
/// - the `settings` metadata's `clock.force-rate`, if not 0, refuses
///   with [`MatchRefusal::ForcedByUser`], flag or not: the user's own
///   setting wins;
/// - Paradiso's own nodes ([`Own`]) and driver-only nodes (made by
///   `support.node.driver`, or named `Dummy-Driver` or
///   `Freewheel-Driver`) are left out;
/// - any other node with [`FORCE_RATE`] present (any value, 0 included),
///   in any state and of any class, counts;
/// - a running node counts unless it is a device (`Audio/Sink`,
///   `Audio/Source`, `Audio/Duplex`: a device runs because a stream is
///   linked to it, and the stream counts). A node whose state never came
///   is taken as running, and a node of no class or another class counts:
///   both fail closed.
///
/// Anything counted refuses with [`MatchRefusal::SharedGraph`], naming
/// it, unless `force_shared`.
pub fn evaluate(
    survey: &Survey,
    own: &Own,
    force_shared: bool,
) -> Result<Vec<String>, MatchRefusal> {
    if let Some(rate) = survey
        .force_rate
        .as_deref()
        .and_then(|text| text.trim().parse::<u32>().ok())
        .filter(|&rate| rate != 0)
    {
        return Err(MatchRefusal::forced_by_user(rate));
    }
    let mut counted: Vec<String> = Vec::new();
    for (id, node) in &survey.nodes {
        let prop = |key: &str| node.props.get(key).map(String::as_str);
        let own_pid = prop("application.process.id")
            .and_then(|pid| pid.trim().parse::<u32>().ok())
            .is_some_and(|pid| pid == own.pid);
        if own_pid {
            continue;
        }
        let driver_only = prop("factory.name") == Some("support.node.driver")
            || matches!(prop("node.name"), Some("Dummy-Driver" | "Freewheel-Driver"));
        if driver_only {
            continue;
        }
        let forces = node.props.contains_key(FORCE_RATE);
        let running = matches!(node.state, None | Some(NodeState::Running));
        let device = matches!(
            prop("media.class"),
            Some("Audio/Sink" | "Audio/Source" | "Audio/Duplex")
        );
        if forces || (running && !device) {
            let name = prop("application.name")
                .or(prop("node.description"))
                .or(prop("node.name"))
                .map(str::to_owned)
                .unwrap_or_else(|| format!("node {id}"));
            if !counted.contains(&name) {
                counted.push(name);
            }
        }
    }
    match (counted.is_empty(), force_shared) {
        (true, _) => Ok(Vec::new()),
        (false, true) => Ok(counted),
        (false, false) => Err(MatchRefusal::shared_graph(counted)),
    }
}

/// Where the reading of the server stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// Waiting for the first round trip: every global announced.
    First(Option<i32>),
    /// Waiting for the second: the bound objects' events delivered.
    Second(Option<i32>),
    Done,
}

/// What the reader of the server is to do next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Next {
    /// Wait for more events.
    Wait,
    /// Ask for the second round trip ([`SurveyReader::asked`] with its
    /// number).
    SyncAgain,
    /// Every event that matters has come: judge this.
    Evaluate(Survey),
}

/// Gathers the server's events, in the order they come, into a
/// [`Survey`], and says when it is complete: after the **second** round
/// trip, since the `Node::Info` and metadata events that binding
/// triggers come after the first (§5.2 step 3). The reader that talks to
/// PipeWire binds every node and the `settings` metadata as they are
/// announced, and calls these.
#[derive(Debug)]
pub struct SurveyReader {
    phase: Phase,
    survey: Survey,
    /// The `settings` metadata's global id, once announced.
    settings: Option<u32>,
}

impl Default for SurveyReader {
    fn default() -> Self {
        SurveyReader {
            phase: Phase::First(None),
            survey: Survey::default(),
            settings: None,
        }
    }
}

impl SurveyReader {
    /// A round trip was asked, numbered `seq`.
    pub fn asked(&mut self, seq: i32) {
        self.phase = match self.phase {
            Phase::First(_) => Phase::First(Some(seq)),
            Phase::Second(_) => Phase::Second(Some(seq)),
            Phase::Done => Phase::Done,
        };
    }

    /// A node was announced, with its registry properties.
    pub fn node(&mut self, id: u32, props: BTreeMap<String, String>) {
        self.survey.nodes.entry(id).or_default().props.extend(props);
    }

    /// A metadata object was announced: true if it is the `settings`
    /// one, to bind.
    pub fn metadata(&mut self, id: u32, name: Option<&str>) -> bool {
        let settings = name == Some("settings");
        if settings {
            self.settings = Some(id);
        }
        settings
    }

    /// The `settings` metadata was announced and could not be bound.
    pub fn settings_unbound(&mut self) {
        self.survey.settings_unread = true;
    }

    /// A global went away.
    pub fn removed(&mut self, id: u32) {
        self.survey.nodes.remove(&id);
        if self.settings == Some(id) {
            self.settings = None;
            self.survey.force_rate = None;
        }
    }

    /// A node's `Node::Info`: its state, if the info says it changed, and
    /// its properties, if they did.
    pub fn node_info(
        &mut self,
        id: u32,
        state: Option<NodeState>,
        props: Option<BTreeMap<String, String>>,
    ) {
        let node = self.survey.nodes.entry(id).or_default();
        if let Some(state) = state {
            node.state = Some(state);
        }
        if let Some(props) = props {
            node.props.extend(props);
        }
    }

    /// A metadata property event on `metadata`, for `subject`.
    pub fn property(
        &mut self,
        metadata: u32,
        subject: u32,
        key: Option<&str>,
        value: Option<&str>,
    ) {
        // The server's own settings are on subject 0.
        if self.settings == Some(metadata) && subject == 0 && key == Some("clock.force-rate") {
            self.survey.force_rate = value.map(str::to_owned);
        }
    }

    /// A round trip numbered `seq` came back.
    pub fn done(&mut self, seq: i32) -> Next {
        match self.phase {
            Phase::First(Some(asked)) if asked == seq => {
                self.phase = Phase::Second(None);
                Next::SyncAgain
            }
            Phase::Second(Some(asked)) if asked == seq => {
                self.phase = Phase::Done;
                Next::Evaluate(std::mem::take(&mut self.survey))
            }
            _ => Next::Wait,
        }
    }
}

/// Reads the whole server ([`SurveyReader`]): binds the registry, every
/// node and the `settings` metadata, and listens, for up to `wait`. It
/// writes nothing to the server. Linux, with the `pipewire` feature.
#[cfg(all(target_os = "linux", feature = "pipewire"))]
pub fn read(wait: std::time::Duration) -> Result<Survey, String> {
    use std::cell::RefCell;
    use std::rc::Rc;

    use ::pipewire as pw;
    use pw::metadata::Metadata;
    use pw::node::{Node, NodeChangeMask};
    use pw::proxy::{Listener, ProxyT};
    use pw::types::ObjectType;

    type Bound = Vec<(Box<dyn ProxyT>, Box<dyn Listener>)>;

    fn owned(dict: &pw::spa::utils::dict::DictRef) -> BTreeMap<String, String> {
        dict.iter()
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect()
    }

    let failed = |error: pw::Error| format!("PipeWire could not be read: {error}");
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(failed)?;
    let context = pw::context::ContextRc::new(&mainloop, None).map_err(failed)?;
    let core = context.connect_rc(None).map_err(failed)?;
    let registry = core.get_registry_rc().map_err(failed)?;
    let reader = Rc::new(RefCell::new(SurveyReader::default()));
    let result: Rc<RefCell<Option<Result<Survey, String>>>> = Rc::new(RefCell::new(None));
    let bound: Rc<RefCell<Bound>> = Rc::new(RefCell::new(Vec::new()));

    let _registry_listener = registry
        .add_listener_local()
        .global({
            let reader = reader.clone();
            let bound = bound.clone();
            let registry = registry.downgrade();
            move |global| {
                let Some(registry) = registry.upgrade() else {
                    return;
                };
                let props = global.props.map(owned).unwrap_or_default();
                match global.type_ {
                    ObjectType::Node => {
                        let id = global.id;
                        reader.borrow_mut().node(id, props);
                        let Ok(node) = registry.bind::<Node, _>(global) else {
                            return;
                        };
                        let reader = reader.clone();
                        let listener =
                            node.add_listener_local()
                                .info(move |info| {
                                    let mask = info.change_mask();
                                    let state = mask.contains(NodeChangeMask::STATE).then(|| {
                                        match info.state() {
                                            pw::node::NodeState::Error(_) => NodeState::Error,
                                            pw::node::NodeState::Creating => NodeState::Creating,
                                            pw::node::NodeState::Suspended => NodeState::Suspended,
                                            pw::node::NodeState::Idle => NodeState::Idle,
                                            pw::node::NodeState::Running => NodeState::Running,
                                        }
                                    });
                                    let props = mask
                                        .contains(NodeChangeMask::PROPS)
                                        .then(|| info.props().map(owned))
                                        .flatten();
                                    reader.borrow_mut().node_info(id, state, props);
                                })
                                .register();
                        bound
                            .borrow_mut()
                            .push((Box::new(node), Box::new(listener)));
                    }
                    ObjectType::Metadata => {
                        let id = global.id;
                        let name = props.get("metadata.name").map(String::as_str);
                        if !reader.borrow_mut().metadata(id, name) {
                            return;
                        }
                        let Ok(metadata) = registry.bind::<Metadata, _>(global) else {
                            // Fails closed: the user's force is unknown.
                            reader.borrow_mut().settings_unbound();
                            return;
                        };
                        let reader = reader.clone();
                        let listener = metadata
                            .add_listener_local()
                            .property(move |subject, key, _, value| {
                                reader.borrow_mut().property(id, subject, key, value);
                                0
                            })
                            .register();
                        bound
                            .borrow_mut()
                            .push((Box::new(metadata), Box::new(listener)));
                    }
                    _ => {}
                }
            }
        })
        .global_remove({
            let reader = reader.clone();
            move |id| reader.borrow_mut().removed(id)
        })
        .register();

    let _core_listener = core
        .add_listener_local()
        .done({
            let reader = reader.clone();
            let result = result.clone();
            let mainloop = mainloop.clone();
            let core = core.clone();
            move |id, seq| {
                if id != pw::core::PW_ID_CORE {
                    return;
                }
                let next = reader.borrow_mut().done(seq.seq());
                match next {
                    Next::Wait => {}
                    Next::SyncAgain => match core.sync(0) {
                        Ok(seq) => reader.borrow_mut().asked(seq.seq()),
                        Err(error) => {
                            *result.borrow_mut() = Some(Err(failed(error)));
                            mainloop.quit();
                        }
                    },
                    Next::Evaluate(survey) => {
                        *result.borrow_mut() = Some(Ok(survey));
                        mainloop.quit();
                    }
                }
            }
        })
        .error({
            let result = result.clone();
            let mainloop = mainloop.clone();
            move |id, _, _, message| {
                if id == pw::core::PW_ID_CORE {
                    *result.borrow_mut() =
                        Some(Err(format!("PipeWire could not be read: {message}")));
                    mainloop.quit();
                }
            }
        })
        .register();

    let first = core.sync(0).map_err(failed)?;
    reader.borrow_mut().asked(first.seq());
    let timer = mainloop.loop_().add_timer({
        let result = result.clone();
        let mainloop = mainloop.clone();
        move |_| {
            result.borrow_mut().get_or_insert_with(|| {
                Err(format!(
                    "PipeWire did not answer within {} s",
                    wait.as_secs_f64()
                ))
            });
            mainloop.quit();
        }
    });
    let _ = timer.update_timer(Some(wait), None);
    mainloop.run();
    drop(timer);
    bound.borrow_mut().clear();
    let outcome = result.borrow_mut().take();
    outcome.unwrap_or_else(|| Err("PipeWire's survey ended with no answer".into()))
}

/// How long the survey waits for PipeWire's answers.
pub const SURVEY_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// What PipeWire's survey (§5.2) says of moving its graph: this
/// process's nodes left out, by its pid ([`Own`]); with what was running
/// and overridden by `force_shared` (`--force-shared-rate`), or why not.
/// Settings that cannot be read fail closed ([`Survey::readable`]), as
/// does a survey that could not be made (the outer error, in words).
/// Waits up to [`SURVEY_WAIT`]. Linux with the `pipewire` feature;
/// elsewhere there is nothing to survey.
pub fn judge(force_shared: bool) -> Result<Result<Vec<String>, MatchRefusal>, String> {
    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    {
        let survey = read(SURVEY_WAIT)?;
        survey.readable()?;
        let own = Own {
            pid: std::process::id(),
        };
        Ok(evaluate(&survey, &own, force_shared))
    }
    #[cfg(not(all(target_os = "linux", feature = "pipewire")))]
    {
        let _ = force_shared;
        Err("this build has no PipeWire".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn props(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    fn node(pairs: &[(&str, &str)], state: Option<NodeState>) -> NodeSeen {
        NodeSeen {
            props: props(pairs),
            state,
        }
    }

    fn survey(nodes: Vec<NodeSeen>) -> Survey {
        Survey {
            nodes: nodes
                .into_iter()
                .enumerate()
                .map(|(i, n)| (i as u32 + 30, n))
                .collect(),
            force_rate: None,
            settings_unread: false,
        }
    }

    fn own() -> Own {
        Own { pid: 4242 }
    }

    const RUNNING: Option<NodeState> = Some(NodeState::Running);
    const IDLE: Option<NodeState> = Some(NodeState::Idle);

    fn firefox() -> NodeSeen {
        node(
            &[
                ("media.class", "Stream/Output/Audio"),
                ("application.name", "Firefox"),
                ("node.name", "Firefox"),
            ],
            RUNNING,
        )
    }

    #[test]
    fn t10_an_empty_server_matches() {
        assert_eq!(evaluate(&Survey::default(), &own(), false), Ok(Vec::new()));
    }

    #[test]
    fn t10_one_running_stream_is_a_shared_graph_unless_the_flag() {
        let s = survey(vec![firefox()]);
        assert_eq!(
            evaluate(&s, &own(), false),
            Err(MatchRefusal::shared_graph(vec!["Firefox".into()]))
        );
        assert_eq!(evaluate(&s, &own(), true), Ok(vec!["Firefox".into()]));
        // Not running: nothing to share.
        let mut idle = firefox();
        idle.state = IDLE;
        assert_eq!(evaluate(&survey(vec![idle]), &own(), false), Ok(Vec::new()));
    }

    #[test]
    fn t10_a_node_whose_state_never_came_counts_as_running() {
        let mut silent = firefox();
        silent.state = None;
        assert_eq!(
            evaluate(&survey(vec![silent]), &own(), false),
            Err(MatchRefusal::shared_graph(vec!["Firefox".into()]))
        );
    }

    #[test]
    fn t10_driver_only_nodes_are_ignored() {
        let s = survey(vec![
            node(
                &[
                    ("factory.name", "support.node.driver"),
                    ("node.name", "Some-Driver"),
                ],
                RUNNING,
            ),
            node(&[("node.name", "Dummy-Driver")], RUNNING),
            node(&[("node.name", "Freewheel-Driver")], RUNNING),
        ]);
        assert_eq!(evaluate(&s, &own(), false), Ok(Vec::new()));
    }

    #[test]
    fn t10_a_device_running_alone_is_ignored() {
        let s = survey(vec![node(
            &[
                ("media.class", "Audio/Sink"),
                ("node.name", "alsa_output.pci"),
            ],
            RUNNING,
        )]);
        assert_eq!(evaluate(&s, &own(), false), Ok(Vec::new()));
    }

    #[test]
    fn t10_a_running_node_with_no_class_counts() {
        let s = survey(vec![node(&[("node.name", "mystery")], RUNNING)]);
        assert_eq!(
            evaluate(&s, &own(), false),
            Err(MatchRefusal::shared_graph(vec!["mystery".into()]))
        );
    }

    #[test]
    fn t10_another_nodes_force_is_a_shared_graph() {
        let s = survey(vec![node(
            &[
                ("media.class", "Audio/Sink"),
                ("node.name", "other"),
                (FORCE_RATE, "96000"),
            ],
            IDLE,
        )]);
        assert_eq!(
            evaluate(&s, &own(), false),
            Err(MatchRefusal::shared_graph(vec!["other".into()]))
        );
    }

    #[test]
    fn t10_the_users_force_wins_even_over_the_flag() {
        let mut s = survey(vec![firefox()]);
        s.force_rate = Some("48000".into());
        assert_eq!(
            evaluate(&s, &own(), false),
            Err(MatchRefusal::forced_by_user(48_000))
        );
        assert_eq!(
            evaluate(&s, &own(), true),
            Err(MatchRefusal::forced_by_user(48_000))
        );
        // 0 is not a force.
        s.force_rate = Some("0".into());
        assert_eq!(evaluate(&s, &own(), true), Ok(vec!["Firefox".into()]));
    }

    #[test]
    fn t10_paradisos_own_nodes_are_ignored() {
        let s = survey(vec![
            node(
                &[
                    ("media.class", "Stream/Input/Audio"),
                    ("application.process.id", "4242"),
                    ("node.name", "paradiso"),
                ],
                RUNNING,
            ),
            node(
                &[
                    ("media.class", "Audio/Source"),
                    ("application.process.id", "4242"),
                    ("node.name", "Paradiso in"),
                    (FORCE_RATE, "44100"),
                ],
                RUNNING,
            ),
        ]);
        assert_eq!(evaluate(&s, &own(), false), Ok(Vec::new()));
    }

    /// R3-I1, B8: another process's card of the same name (the defaults
    /// are shared) is not this card's: by its pid, or with none, it
    /// counts, and its force gives `SharedGraph`.
    #[test]
    fn t10_another_card_of_the_same_name_is_a_shared_graph() {
        for pid in [Some("77"), None] {
            let mut pairs = vec![
                ("media.class", "Audio/Source"),
                ("node.name", "Paradiso in"),
                (FORCE_RATE, "44100"),
            ];
            pairs.extend(pid.map(|pid| ("application.process.id", pid)));
            let s = survey(vec![node(&pairs, IDLE)]);
            assert_eq!(
                evaluate(&s, &own(), false),
                Err(MatchRefusal::shared_graph(vec!["Paradiso in".into()])),
                "{pid:?}"
            );
        }
    }

    /// The user's force, unreadable, fails closed: the `settings`
    /// metadata announced and not bound, or a `clock.force-rate` that is
    /// not a number.
    #[test]
    fn settings_that_cannot_be_read_fail_closed() {
        let mut s = Survey::default();
        assert_eq!(s.readable(), Ok(()));
        s.force_rate = Some("0".into());
        assert_eq!(s.readable(), Ok(()));
        s.force_rate = Some("fast".into());
        assert_eq!(
            s.readable(),
            Err("PipeWire's clock.force-rate setting is not a rate (\"fast\")".into())
        );
        let mut reader = SurveyReader::default();
        reader.asked(1);
        assert!(reader.metadata(50, Some("settings")));
        reader.settings_unbound();
        assert_eq!(reader.done(1), Next::SyncAgain);
        reader.asked(2);
        let Next::Evaluate(survey) = reader.done(2) else {
            panic!("not evaluated");
        };
        assert_eq!(
            survey.readable(),
            Err("PipeWire's settings could not be read".into())
        );
    }

    #[test]
    fn t10_another_paradiso_card_forcing_0_is_a_shared_graph_in_any_state() {
        for state in [RUNNING, IDLE, Some(NodeState::Suspended), None] {
            let s = survey(vec![node(
                &[
                    ("media.class", "Audio/Source"),
                    ("node.name", "Paradiso other"),
                    ("application.process.id", "77"),
                    (FORCE_RATE, "0"),
                ],
                state,
            )]);
            assert_eq!(
                evaluate(&s, &own(), false),
                Err(MatchRefusal::shared_graph(vec!["Paradiso other".into()])),
                "{state:?}"
            );
        }
    }

    #[test]
    fn t10_a_sink_forcing_44100_while_not_running_is_a_shared_graph() {
        let s = survey(vec![node(
            &[
                ("media.class", "Audio/Sink"),
                ("node.name", "quiet sink"),
                (FORCE_RATE, "44100"),
            ],
            Some(NodeState::Suspended),
        )]);
        assert_eq!(
            evaluate(&s, &own(), false),
            Err(MatchRefusal::shared_graph(vec!["quiet sink".into()]))
        );
    }

    /// The reader against the PipeWire daemon of the machine running the
    /// tests: it only binds and listens, but it needs a daemon, so it is
    /// not run (`--ignored` by hand, on a bench).
    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    #[test]
    #[ignore = "needs a running PipeWire daemon: run by hand on a bench"]
    fn the_reader_surveys_a_running_server() {
        let survey = read(std::time::Duration::from_secs(2)).unwrap();
        assert!(!survey.nodes.is_empty());
    }

    /// T10b: the reader judges only after the second round trip; the
    /// info and settings events that come between the two are in what it
    /// judges.
    #[test]
    fn t10b_the_reader_evaluates_only_after_the_second_sync() {
        let mut reader = SurveyReader::default();
        reader.asked(1);
        reader.node(
            40,
            props(&[("media.class", "Stream/Output/Audio"), ("node.name", "mpv")]),
        );
        reader.node(
            41,
            props(&[("media.class", "Audio/Sink"), ("node.name", "dac")]),
        );
        assert!(reader.metadata(50, Some("settings")));
        assert!(!reader.metadata(51, Some("default")));
        // A round trip that is not the one asked changes nothing.
        assert_eq!(reader.done(7), Next::Wait);
        assert_eq!(reader.done(1), Next::SyncAgain);
        reader.asked(2);
        // The binds' events, after the first round trip.
        reader.node_info(40, Some(NodeState::Idle), None);
        reader.node_info(
            41,
            Some(NodeState::Running),
            Some(props(&[
                ("media.class", "Audio/Sink"),
                ("node.name", "dac"),
                (FORCE_RATE, "48000"),
            ])),
        );
        reader.property(51, 0, Some("clock.force-rate"), Some("96000"));
        reader.property(50, 1, Some("clock.force-rate"), Some("88200"));
        reader.property(50, 0, Some("clock.force-rate"), Some("44100"));
        let Next::Evaluate(survey) = reader.done(2) else {
            panic!("not evaluated after the second round trip");
        };
        assert_eq!(survey.nodes[&40].state, Some(NodeState::Idle));
        assert_eq!(survey.nodes[&41].props[FORCE_RATE], "48000");
        assert_eq!(survey.force_rate.as_deref(), Some("44100"));
        assert_eq!(
            evaluate(&survey, &own(), true),
            Err(MatchRefusal::forced_by_user(44_100))
        );
        // Once judged, it is done.
        assert_eq!(reader.done(2), Next::Wait);
    }

    #[test]
    fn t10b_a_node_removed_before_the_judgement_is_not_judged() {
        let mut reader = SurveyReader::default();
        reader.asked(1);
        reader.node(
            40,
            props(&[("media.class", "Stream/Output/Audio"), ("node.name", "mpv")]),
        );
        assert_eq!(reader.done(1), Next::SyncAgain);
        reader.asked(2);
        reader.removed(40);
        let Next::Evaluate(survey) = reader.done(2) else {
            panic!("not evaluated");
        };
        assert!(survey.nodes.is_empty());
    }
}
