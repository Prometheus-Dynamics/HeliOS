//! The one LED state manager (docs/led-states.md). It owns the light ring's application layer (Lemnos `pixels/1`)
//! and draws the board's states there: idle, looking, target, fault, and what the API or a graph asks for. Nothing
//! else in HeliOS writes the ring. Lemnos draws its own looks over it (flashing and updating, the lamp test,
//! `locate`, a brightness ceiling) and those always win.
//!
//! A state's look is a Lemnos pattern in Lemnos's words (`breathe #0040ff period=4000 brightness=31`), drawn by
//! Lemnos's own pattern code, so what HeliOS draws and what the indicator draws are the same. The looks below ship in
//! the program; a user's edits are kept beside the settings and override one by name.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use lemnos_driver_indicator::pattern::{self, Pattern};
use orion::{Address, Options, Orion, Patience};
use serde_json::{Map, Value, json};

use crate::orion_bridge::{call_lemnos_method, drain_orion, send_ring_pixels};
use crate::settings_store::{self, Settings};

/// The looks the program ships, by state.
const SHIPPED: [(&str, &str); 6] = [
    ("idle", "breathe #0040ff period=4000 brightness=31"),
    ("looking", "comet #00c8ff period=1200 tail=6 brightness=31"),
    ("target", "solid #00ff40 brightness=38"),
    ("fault", "halves #ff8000 #000000 period=1000 brightness=38"),
    // 131 mA of ring on a Raze, against 416 mA at 255 (docs/led-states.md).
    ("illuminate", "solid #ffffff brightness=96"),
    ("off", "off"),
];

/// How often a moving look is drawn: 25 frames a second. A frame like the last is not sent.
const MOVING: Duration = Duration::from_millis(40);
/// How often what the board is doing is looked at while the look is still.
const STILL: Duration = Duration::from_millis(100);
/// A still frame is shown again this often: lemnos-orion drops a caller it has not heard from for a minute.
const KEEP_ALIVE: Duration = Duration::from_secs(20);
/// How often Lemnos's layer over ours is read.
const OVER_TICK: Duration = Duration::from_secs(2);
/// A target counts as seen this long after the last result that held one, so one missed frame does not blink.
const SEEN_FOR_MS: u64 = 300;
/// How long a fault lasts before it shows.
const FAULT_AFTER_S: u64 = 3;
/// How long the API's ask shows when it does not say.
const HOLD_S: u64 = 60;

/// Who may ask, lowest first: the highest class shows, and the newest ask within one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Class {
    Board,
    Alert,
    Illuminate,
    Api,
}

impl Class {
    fn name(self) -> &'static str {
        match self {
            Class::Board => "board",
            Class::Alert => "alert",
            Class::Illuminate => "illuminate",
            Class::Api => "api",
        }
    }
}

/// One ask for the ring.
#[derive(Clone, Debug)]
struct Ask {
    source: String,
    class: Class,
    state: String,
    /// `illuminate`'s level, 0 to 100.
    level: u8,
    /// A raw frame (`custom`), in place of a look.
    frame: Option<Vec<[u8; 4]>>,
    /// When the ask ends by itself.
    until: Option<Instant>,
    seq: u64,
}

impl Ask {
    /// A light a pipeline detects by outranks everything but a person at the API.
    fn rank(&self) -> (Class, u64) {
        let class = if self.state == "illuminate" {
            self.class.max(Class::Illuminate)
        } else {
            self.class
        };
        (class, self.seq)
    }
}

/// What Lemnos shows over our layer.
#[derive(Clone, Debug, Default, PartialEq)]
struct Over {
    layer: Option<String>,
    ceiling: Option<String>,
    holder: Option<String>,
}

struct Inner {
    looks: Settings,
    path: PathBuf,
    asks: Vec<Ask>,
    seq: u64,
    /// The ring's Orion resource and its LEDs.
    ring: Option<(String, usize)>,
    over: Over,
    /// Why the ring cannot be drawn on.
    refused: Option<String>,
}

/// What to draw now.
#[derive(Clone, Debug, PartialEq)]
enum Draw {
    Look {
        state: String,
        text: String,
        level: u8,
    },
    Frame(Vec<[u8; 4]>),
}

pub(crate) struct Leds {
    inner: Mutex<Inner>,
    changed: Condvar,
}

fn shipped() -> Map<String, Value> {
    SHIPPED
        .iter()
        .map(|(name, look)| ((*name).to_owned(), json!(look)))
        .collect()
}

impl Leds {
    /// The manager, with the user's looks from beside the settings file.
    pub(crate) fn new(settings: &std::path::Path) -> Arc<Self> {
        let path = settings.with_file_name("led-states.json");
        let (looks, said) = settings_store::load(&path, shipped());
        if let Some(said) = said {
            crate::faults::note(&format!("led states: {said}"));
        }
        Arc::new(Self {
            inner: Mutex::new(Inner {
                looks,
                path,
                asks: vec![Ask {
                    source: "the board".into(),
                    class: Class::Board,
                    state: "idle".into(),
                    level: 100,
                    frame: None,
                    until: None,
                    seq: 0,
                }],
                seq: 0,
                ring: None,
                over: Over::default(),
                refused: None,
            }),
            changed: Condvar::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The board's ring as Lemnos offers it now, or none.
    pub(crate) fn set_ring(&self, ring: Option<(String, usize)>) {
        let mut inner = self.lock();
        if inner.ring != ring {
            inner.ring = ring;
            self.changed.notify_all();
        }
    }

    /// The calls of the board API that are the manager's.
    pub(crate) fn call(&self, name: &str, args: &Value) -> Result<Value, String> {
        let now = Instant::now();
        let answer = {
            let mut inner = self.lock();
            match name {
                "led.states" => Ok(inner.states()),
                "led.state.set" => {
                    inner.edit(text_arg(args, "name")?, Some(text_arg(args, "look")?))
                }
                "led.state.restore" => inner.edit(text_arg(args, "name")?, None),
                "led.status" => {
                    inner.expire(now);
                    Ok(inner.status())
                }
                "led.request" => {
                    let state = text_arg(args, "state")?;
                    inner.look(state)?;
                    let level = args.get("level").and_then(Value::as_f64).unwrap_or(100.0);
                    let until = hold(args, now);
                    let seq = inner.ask("the API", Class::Api, state, level, None, until);
                    Ok(inner.told(seq))
                }
                "led.release" => Ok(json!({ "released": inner.end("the API", Class::Api) })),
                "board.ring.set" => {
                    let Some((resource, _)) = inner.ring.clone() else {
                        return Err("this board has no light ring".into());
                    };
                    let frame = pixels(args)?;
                    let count = frame.len();
                    let until = hold(args, now);
                    inner.ask("the API", Class::Api, "custom", 100.0, Some(frame), until);
                    Ok(json!({ "ok": true, "resource": resource, "count": count }))
                }
                _ => Err(format!("unknown LED call `{name}`")),
            }
        };
        self.changed.notify_all();
        answer
    }

    /// Takes what the board is doing, and gives what to draw, the ring and the status.
    fn scene(
        &self,
        now: Instant,
        running: bool,
        seen: bool,
        fault: Option<&str>,
    ) -> (Draw, Option<(String, usize)>, Value) {
        let mut inner = self.lock();
        inner.expire(now);
        let state = match (running, seen) {
            (true, true) => "target",
            (true, false) => "looking",
            (false, _) => "idle",
        };
        inner.ask("the board", Class::Board, state, 100.0, None, None);
        match fault {
            Some(why) => {
                inner.ask(why, Class::Alert, "fault", 100.0, None, None);
                inner
                    .asks
                    .retain(|a| a.class != Class::Alert || a.source == why);
            }
            None => inner.asks.retain(|a| a.class != Class::Alert),
        }
        let top = inner.top().clone();
        let draw = match top.frame {
            Some(frame) => Draw::Frame(frame),
            None => Draw::Look {
                text: inner.look(&top.state).unwrap_or_else(|_| "off".into()),
                state: top.state,
                level: top.level,
            },
        };
        (draw, inner.ring.clone(), inner.status())
    }
}

impl Inner {
    /// The look of `state`: the user's, else the shipped one.
    fn look(&self, state: &str) -> Result<String, String> {
        let (_, plain) = SHIPPED
            .iter()
            .find(|(name, _)| *name == state)
            .ok_or_else(|| format!("there is no LED state `{state}`"))?;
        let kept = self.looks.merged()[state].as_str().map(str::to_owned);
        Ok(kept
            .filter(|text| pattern::parse(text, 255).is_ok())
            .unwrap_or_else(|| (*plain).to_owned()))
    }

    fn states(&self) -> Value {
        SHIPPED
            .iter()
            .map(|(name, plain)| {
                let look = self.look(name).unwrap_or_default();
                json!({ "name": name, "look": look, "shipped": plain, "default": look == *plain })
            })
            .collect()
    }

    /// Keeps `look` for `name`, or, with none, gives the shipped one back. Any look Lemnos can draw is taken.
    fn edit(&mut self, name: &str, look: Option<&str>) -> Result<Value, String> {
        self.look(name)?;
        if let Some(text) = look {
            pattern::parse(text, 255).map_err(|e| e.0.to_owned())?;
        }
        let mut looks = self.looks.clone();
        looks.choose(&Map::from_iter([(name.to_owned(), json!(look))]));
        settings_store::store(&self.path, &looks)
            .map_err(|e| format!("cannot keep the look in {}: {e}", self.path.display()))?;
        self.looks = looks;
        let states = self.states();
        Ok(states
            .as_array()
            .and_then(|all| all.iter().find(|s| s["name"] == name))
            .cloned()
            .unwrap_or_default())
    }

    /// Puts an ask in, in place of the source's last in that class. One that changes nothing keeps its place.
    fn ask(
        &mut self,
        source: &str,
        class: Class,
        state: &str,
        level: f64,
        frame: Option<Vec<[u8; 4]>>,
        until: Option<Instant>,
    ) -> u64 {
        let level = level.clamp(0.0, 100.0) as u8;
        if let Some(ask) = self
            .asks
            .iter_mut()
            .find(|a| a.source == source && a.class == class)
        {
            if ask.state != state {
                self.seq += 1;
                ask.seq = self.seq;
                state.clone_into(&mut ask.state);
            }
            (ask.level, ask.frame, ask.until) = (level, frame, until);
            return ask.seq;
        }
        self.seq += 1;
        self.asks.push(Ask {
            source: source.to_owned(),
            class,
            state: state.to_owned(),
            level,
            frame,
            until,
            seq: self.seq,
        });
        self.seq
    }

    fn end(&mut self, source: &str, class: Class) -> bool {
        let had = self.asks.len();
        self.asks.retain(|a| a.source != source || a.class != class);
        self.asks.len() != had
    }

    fn expire(&mut self, now: Instant) {
        self.asks.retain(|a| a.until.is_none_or(|at| at > now));
    }

    /// The ask that shows. The board's own never ends, so there is one.
    fn top(&self) -> &Ask {
        self.asks
            .iter()
            .max_by_key(|a| a.rank())
            .expect("the board's own ask never ends")
    }

    /// What an asker is told: whether it shows, and if not, what covers it.
    fn told(&self, seq: u64) -> Value {
        let top = self.top();
        if top.seq != seq {
            return json!({
                "showing": false,
                "because": format!("covered by {} ({})", top.source, top.rank().0.name()),
            });
        }
        match self.covered() {
            Some(why) => json!({ "showing": false, "because": why }),
            None => json!({ "showing": true, "because": null }),
        }
    }

    /// Why the ring does not show our top ask, if it does not.
    fn covered(&self) -> Option<String> {
        if self.ring.is_none() {
            return Some("this board has no light ring".into());
        }
        if let Some(why) = &self.refused {
            return Some(why.clone());
        }
        match self.over.layer.as_deref() {
            Some("state") => return Some("Lemnos shows the board's update over it".into()),
            Some("lamp") => return Some("Lemnos runs the lamp test over it".into()),
            Some("locate") => return Some("the board is being located".into()),
            _ => {}
        }
        match self.over.ceiling.as_deref() {
            Some("0") => Some(format!(
                "the ring is held dark by {}",
                self.over.holder.as_deref().unwrap_or("another caller")
            )),
            _ => None,
        }
    }

    fn status(&self) -> Value {
        let top = self.top();
        let mut waiting: Vec<&Ask> = self.asks.iter().filter(|a| a.seq != top.seq).collect();
        waiting.sort_by_key(|a| std::cmp::Reverse(a.rank()));
        json!({
            "state": top.state,
            "source": top.source,
            "class": top.rank().0.name(),
            "covered": self.covered(),
            "waiting": waiting
                .iter()
                .map(|a| json!({ "state": a.state, "source": a.source, "class": a.rank().0.name() }))
                .collect::<Vec<_>>(),
            "leds": self.ring.as_ref().map_or(0, |(_, leds)| *leds),
            "ceiling": self.over.ceiling.as_deref().and_then(|c| c.parse::<u8>().ok()),
        })
    }
}

fn text_arg<'a>(args: &'a Value, name: &str) -> Result<&'a str, String> {
    args.get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("`{name}` is a string"))
}

/// When an ask of the API ends: `hold_s` from now, 0 for never.
fn hold(args: &Value, now: Instant) -> Option<Instant> {
    match args.get("hold_s").and_then(Value::as_u64).unwrap_or(HOLD_S) {
        0 => None,
        s => Some(now + Duration::from_secs(s.min(86_400))),
    }
}

/// `board.ring.set`'s pixels: 1 to 256 of [r, g, b, w].
pub(crate) fn pixels(args: &Value) -> Result<Vec<[u8; 4]>, String> {
    let all = args
        .get("pixels")
        .and_then(Value::as_array)
        .ok_or("board.ring.set requires `pixels` array")?;
    if all.is_empty() || all.len() > 256 {
        return Err("pixels must contain between 1 and 256 RGBW entries".into());
    }
    all.iter()
        .map(|p| {
            serde_json::from_value(p.clone())
                .map_err(|_| "each pixel is [r,g,b,w], 0 to 255".into())
        })
        .collect()
}

/// A look being drawn: its time and, for a breath, where it is in it.
struct Player {
    draw: Draw,
    pattern: Pattern,
    began: Instant,
    last: Instant,
    phase: u32,
}

impl Player {
    fn new(draw: Draw, now: Instant) -> Self {
        let text = match &draw {
            Draw::Look { text, .. } => text.as_str(),
            Draw::Frame(_) => "off",
        };
        let mut pattern = pattern::parse(text, 255)
            .unwrap_or_else(|_| pattern::parse("off", 255).expect("Lemnos draws `off`"));
        if let Draw::Look { state, level, .. } = &draw
            && state == "illuminate"
        {
            pattern.brightness = (u16::from(pattern.brightness) * u16::from(*level) / 100) as u8;
        }
        Self {
            draw,
            pattern,
            began: now,
            last: now,
            phase: 0,
        }
    }

    fn frame(&mut self, now: Instant, leds: usize) -> Vec<[u8; 4]> {
        if let Draw::Frame(given) = &self.draw {
            let mut frame = given.clone();
            frame.resize(leds, [0; 4]);
            return frame;
        }
        if let Some(breath) = self.pattern.breath() {
            let dt = now.duration_since(self.last).as_nanos() as u64;
            self.phase = pattern::advance(self.phase, dt, breath.period_at(None));
        }
        self.last = now;
        let mut bytes = vec![0; leds * 4];
        let elapsed = now.duration_since(self.began).as_millis() as u64;
        pattern::draw(&self.pattern, leds, None, elapsed, self.phase, &mut bytes);
        bytes.as_chunks::<4>().0.to_vec()
    }
}

/// The fault that shows, if one a user must act on has lasted: a pipeline that cannot run or gives nothing, or
/// daedalusd gone.
fn fault_shown(faults: &[Value]) -> Option<String> {
    faults.iter().find_map(|f| {
        let name = f["name"].as_str()?;
        let acts = name == "daedalusd" || name.starts_with("pipeline ");
        (acts && f["seconds"].as_u64()? >= FAULT_AFTER_S).then(|| name.to_owned())
    })
}

/// The manager's thread: draws until `shutdown`, on an Orion connection of its own, so the ring's layer is its alone
/// and a busy call elsewhere never stills a look. `sight` gives whether a pipeline runs and how many milliseconds
/// ago one last saw a target; `publish` sends the status when it changes.
pub(crate) fn run(
    leds: &Leds,
    addr: &Address,
    sight: impl Fn() -> (bool, Option<u64>),
    publish: impl Fn(Value),
    shutdown: &AtomicBool,
) {
    let mut status = Value::Null;
    let mut orion: Option<Orion> = None;
    let mut player: Option<Player> = None;
    // The frame the ring shows, where, and when it was sent.
    let mut sent: Option<(String, Vec<[u8; 4]>, Instant)> = None;
    let mut over_at: Option<Instant> = None;
    let mut retry_at = Instant::now();

    while !shutdown.load(Ordering::Relaxed) {
        let now = Instant::now();
        let (running, seen) = sight();
        let seen = seen.is_some_and(|ms| ms < SEEN_FOR_MS);
        let fault = fault_shown(&crate::faults::in_force());
        let (draw, ring, says) = leds.scene(now, running, seen, fault.as_deref());
        if says != status {
            publish(says.clone());
            status = says;
        }

        let lost = orion.as_ref().is_some_and(|o| drain_orion(o, 64).is_err());
        if lost || ring.is_none() {
            orion = None;
            sent = None;
            over_at = None;
        }
        if let Some((resource, count)) = ring
            && now >= retry_at
        {
            if orion.is_none() {
                let opts = Options {
                    patience: Patience::Within(Duration::from_secs(3)),
                    ..Options::default()
                };
                match Orion::connect_with(addr, "helios-api-leds", opts) {
                    Ok(made) => orion = Some(made),
                    Err(_) => retry_at = now + Duration::from_secs(2),
                }
            }
            if let Some(orion) = &orion {
                if player.as_ref().is_none_or(|p| p.draw != draw) {
                    player = Some(Player::new(draw, now));
                }
                let frame = player
                    .as_mut()
                    .map(|p| p.frame(now, count))
                    .unwrap_or_default();
                let stale = sent.as_ref().is_none_or(|(on, was, at)| {
                    *on != resource || *was != frame || now.duration_since(*at) >= KEEP_ALIVE
                });
                if stale {
                    let refused = send_ring_pixels(orion, &resource, &frame).err();
                    if refused.is_some() {
                        retry_at = now + Duration::from_secs(2);
                        sent = None;
                    } else {
                        sent = Some((resource.clone(), frame, now));
                    }
                    leds.lock().refused = refused;
                }
                if over_at.is_none_or(|at| now.duration_since(at) >= OVER_TICK) {
                    over_at = Some(now);
                    let read = |what| {
                        call_lemnos_method(
                            orion,
                            &resource,
                            "indicator/1",
                            what,
                            &[],
                            Duration::from_secs(2),
                        )
                        .ok()
                        .map(|b| String::from_utf8_lossy(&b).trim().to_owned())
                    };
                    let over = Over {
                        layer: read("layer"),
                        ceiling: read("ceiling"),
                        holder: read("ceiling_holder"),
                    };
                    leds.lock().over = over;
                }
            }
        }

        let moving = player
            .as_ref()
            .is_some_and(|p| pattern::next_change(&p.pattern, 16, 0).is_some());
        let wait = if moving { MOVING } else { STILL };
        let spent = now.elapsed();
        let guard = leds.lock();
        drop(
            leds.changed
                .wait_timeout(
                    guard,
                    wait.saturating_sub(spent).max(Duration::from_millis(5)),
                )
                .map(|(guard, _)| guard)
                .unwrap_or_else(|e| e.into_inner().0),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leds(tag: &str) -> Arc<Leds> {
        let dir = std::env::temp_dir().join(format!("helios-led-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let leds = Leds::new(&dir.join("settings.json"));
        leds.set_ring(Some(("lemnos.lights".into(), 16)));
        leds
    }

    fn state(leds: &Leds) -> String {
        leds.lock().top().state.clone()
    }

    #[test]
    fn the_board_shows_what_it_is_doing() {
        let leds = leds("doing");
        let now = Instant::now();
        for (running, seen, want) in [
            (false, false, "idle"),
            (true, false, "looking"),
            (true, true, "target"),
            (true, false, "looking"),
            (false, false, "idle"),
        ] {
            let (draw, ring, status) = leds.scene(now, running, seen, None);
            assert!(matches!(draw, Draw::Look { state, .. } if state == want));
            assert_eq!(status["state"], want);
            assert_eq!(ring, Some(("lemnos.lights".into(), 16)));
        }
        assert_eq!(leds.lock().asks.len(), 1);
    }

    #[test]
    fn a_fault_shows_over_the_board_and_goes_when_it_ends() {
        let leds = leds("fault");
        let now = Instant::now();
        leds.scene(now, true, true, Some("pipeline apriltag-live"));
        assert_eq!(state(&leds), "fault");
        let (_, _, status) = leds.scene(now, true, true, Some("daedalusd"));
        assert_eq!(status["source"], "daedalusd");
        assert_eq!(status["waiting"].as_array().unwrap().len(), 1);
        leds.scene(now, true, true, None);
        assert_eq!(state(&leds), "target");
        let of = |name: &str, seconds: u64| json!({ "name": name, "seconds": seconds });
        assert_eq!(fault_shown(&[of("orion", 90), of("pipeline a", 1)]), None);
        assert_eq!(
            fault_shown(&[of("orion", 90), of("pipeline a", 3)]),
            Some("pipeline a".into())
        );
    }

    #[test]
    fn two_ask_and_the_one_covered_is_told_and_gets_the_ring_back() {
        let leds = leds("two");
        let mut inner = leds.lock();
        let a = inner.ask("graph a", Class::Board, "looking", 100.0, None, None);
        assert_eq!(inner.told(a)["showing"], true);
        let b = inner.ask("graph b", Class::Board, "target", 100.0, None, None);
        assert_eq!(inner.told(b)["showing"], true);
        assert_eq!(inner.told(a)["because"], "covered by graph b (board)");
        // Asking for the same again is no newer.
        inner.ask("graph a", Class::Board, "looking", 100.0, None, None);
        assert_eq!(inner.top().source, "graph b");
        assert!(inner.end("graph b", Class::Board));
        assert_eq!(inner.told(a)["showing"], true);
    }

    #[test]
    fn a_light_a_pipeline_detects_by_stays_through_a_fault() {
        let leds = leds("light");
        leds.lock()
            .ask("graph a", Class::Board, "illuminate", 50.0, None, None);
        let (draw, _, status) = leds.scene(Instant::now(), true, false, Some("daedalusd"));
        assert!(matches!(draw, Draw::Look { state, level: 50, .. } if state == "illuminate"));
        assert_eq!(status["waiting"][0]["state"], "fault");
        // The level scales the light.
        let mut player = Player::new(
            Draw::Look {
                state: "illuminate".into(),
                text: "solid #ffffff brightness=255".into(),
                level: 50,
            },
            Instant::now(),
        );
        let frame = player.frame(Instant::now(), 16);
        assert!(
            frame.iter().all(|p| (126..=128).contains(&p[0])),
            "{frame:?}"
        );
    }

    #[test]
    fn an_api_ask_ends_by_itself_or_on_release() {
        let leds = leds("api");
        let now = Instant::now();
        let told = leds
            .call("led.request", &json!({ "state": "off", "hold_s": 5 }))
            .unwrap();
        assert_eq!(told["showing"], true);
        leds.scene(now + Duration::from_secs(4), true, true, Some("daedalusd"));
        assert_eq!(state(&leds), "off");
        leds.scene(now + Duration::from_secs(6), true, true, None);
        assert_eq!(state(&leds), "target");

        let dots = json!({ "pixels": [[1, 2, 3, 4]], "hold_s": 0 });
        let set = leds.call("board.ring.set", &dots).unwrap();
        assert_eq!(set["count"], 1);
        let (draw, _, _) = leds.scene(now + Duration::from_secs(90_000), false, false, None);
        let frame = Player::new(draw, now).frame(now, 3);
        assert_eq!(frame, [[1, 2, 3, 4], [0; 4], [0; 4]]);
        assert_eq!(
            leds.call("led.release", &json!({})).unwrap()["released"],
            true
        );
        assert_eq!(
            leds.call("led.release", &json!({})).unwrap()["released"],
            false
        );

        for bad in [
            json!([]),
            json!([[1, 2, 3]]),
            json!([[1, 2, 3, 256]]),
            json!(7),
        ] {
            assert!(
                leds.call("board.ring.set", &json!({ "pixels": bad }))
                    .is_err()
            );
        }
        assert!(
            leds.call("led.request", &json!({ "state": "party" }))
                .is_err()
        );
    }

    #[test]
    fn an_asker_is_told_what_lemnos_shows_over_it() {
        let leds = leds("over");
        let ask = || {
            leds.call("led.request", &json!({ "state": "target" }))
                .unwrap()
        };
        leds.lock().over.layer = Some("locate".into());
        assert_eq!(ask()["because"], "the board is being located");
        leds.lock().over = Over {
            layer: Some("app".into()),
            ceiling: Some("0".into()),
            holder: Some("caller 7".into()),
        };
        assert_eq!(ask()["because"], "the ring is held dark by caller 7");
        leds.lock().over.ceiling = Some("none".into());
        assert_eq!(ask()["showing"], true);
        leds.set_ring(None);
        assert_eq!(ask()["because"], "this board has no light ring");
    }

    #[test]
    fn a_look_is_edited_kept_and_restored() {
        let leds = leds("edit");
        let dark = json!({ "name": "fault", "look": "solid #ff0000 brightness=0" });
        assert_eq!(leds.call("led.state.set", &dark).unwrap()["default"], false);
        let path = leds.lock().path.clone();
        let again = Leds::new(&path.with_file_name("settings.json"));
        assert_eq!(
            again.lock().look("fault").unwrap(),
            "solid #ff0000 brightness=0"
        );
        let back = again
            .call("led.state.restore", &json!({ "name": "fault" }))
            .unwrap();
        assert_eq!(back["default"], true);
        for (name, look) in [("fault", "sparkle #fff"), ("party", "off")] {
            let args = json!({ "name": name, "look": look });
            assert!(leds.call("led.state.set", &args).is_err());
        }
        assert_eq!(
            leds.call("led.states", &json!({}))
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            6
        );
    }

    #[test]
    fn every_shipped_look_draws_what_it_says() {
        let now = Instant::now();
        let frames = |name: &str| -> Vec<Vec<[u8; 4]>> {
            let (state, text) = SHIPPED.iter().find(|(n, _)| *n == name).unwrap();
            let draw = Draw::Look {
                state: (*state).into(),
                text: (*text).into(),
                level: 100,
            };
            let mut player = Player::new(draw, now);
            (0..125)
                .map(|i| player.frame(now + MOVING * i, 16))
                .collect()
        };
        let lit = |f: &Vec<[u8; 4]>| f.iter().filter(|p| p.iter().any(|c| *c > 0)).count();
        // Idle breathes blue, never dark, dim.
        let idle = frames("idle");
        assert!(
            idle.iter()
                .all(|f| lit(f) == 16 && f.iter().all(|p| p[0] == 0 && p[2] <= 31))
        );
        assert!(idle.iter().any(|f| f[0][2] == 31) && idle.iter().any(|f| f[0][2] < 8));
        // Looking has a head that goes round, and never the whole ring.
        let looking = frames("looking");
        assert!(looking.iter().all(|f| (1..16).contains(&lit(f))));
        assert_ne!(looking[0], looking[10]);
        // A target is green and still; off is dark.
        let target = frames("target");
        assert!(
            target
                .iter()
                .all(|f| *f == target[0] && f.iter().all(|p| p[1] == 38 && p[0] == 0))
        );
        assert!(frames("off").iter().all(|f| lit(f) == 0));
        // A fault moves, amber.
        let fault = frames("fault");
        assert!(fault.iter().any(|f| *f != fault[0]));
        assert!(fault.iter().flatten().all(|p| p[2] == 0 && p[0] >= p[1]));
    }
}
