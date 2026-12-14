// Complete implementation with all features
// This is a large file - implementing: selection, editing, association workflow, directory dialogs, type parsing

slint::include_modules!();

use rs_dma_lib::{
    io::{load_project, project_path_from_name, save_project, save_project_by_name},
    rust_parser::ingest_rust_sources,
    Association, Message, ObjectInstantiation, RucdProject, RustEnum, RustField, RustService,
    RustType,
};
use slint::{Model as _, ModelRc, SharedString, VecModel};
use std::cell::RefCell;
use std::rc::Rc;

/// Installs the winit event hooks needed by the custom title bar.
///
/// Slint's `.slint` `Window` has no active/focused property exposed to the UI
/// (the winit backend tracks it internally), so the frame's active-vs-inactive
/// look is driven from here instead: `WindowEvent::Focused` is intercepted
/// before Slint sees it and mirrored onto the `window_active` property.
///
/// The backend has to be selected before any component exists, so the handler
/// cannot own the window directly: it reads a weak handle out of `slot`, which
/// `main` fills in right after constructing the window.
///
/// Returns a no-op slot when the winit backend cannot be selected (for example
/// on a host with no display): the title bar then simply keeps its active look
/// instead of the editor failing to start.
fn install_titlebar_focus_hook() -> Rc<RefCell<Option<slint::Weak<MainWindow>>>> {
    use slint::winit_030::{winit, CustomApplicationHandler, EventResult};

    let slot = Rc::new(RefCell::new(None::<slint::Weak<MainWindow>>));

    struct FocusHandler {
        slot: Rc<RefCell<Option<slint::Weak<MainWindow>>>>,
    }

    impl CustomApplicationHandler for FocusHandler {
        fn window_event(
            &mut self,
            _event_loop: &winit::event_loop::ActiveEventLoop,
            _window_id: winit::window::WindowId,
            _winit_window: Option<&winit::window::Window>,
            _slint_window: Option<&slint::Window>,
            event: &winit::event::WindowEvent,
        ) -> EventResult {
            let winit::event::WindowEvent::Focused(focused) = event else {
                // Always let Slint handle every other event as usual.
                return EventResult::Propagate;
            };
            // `Weak` is `Clone` but not `Copy`, so read a copy out rather than
            // taking the slot, which would lose the handle after one event.
            let weak = self.slot.borrow().clone();
            if let Some(win) = weak.and_then(|weak| weak.upgrade()) {
                win.set_window_active(*focused);
            }
            EventResult::Propagate
        }
    }

    // Passing a backend option requires naming the backend, and "winit" is
    // already the desktop Linux default. An explicit SLINT_BACKEND still wins,
    // because forcing a name here would make that env var silently inert; the
    // handler is simply unused if it selects a non-winit backend.
    let mut selector = slint::BackendSelector::new()
        .with_winit_custom_application_handler(FocusHandler { slot: slot.clone() });
    if std::env::var_os("SLINT_BACKEND").is_none() {
        selector = selector.backend_name("winit".to_string());
    }
    let result = selector.select();

    // A failure here only means the frame cannot dim when unfocused.
    if let Err(err) = result {
        println!("rust-side: warning: could not install window focus hook: {err}");
    }

    slot
}

/// What the user has selected on the canvas. Object and message selection
/// are mutually exclusive: the Properties pane shows the matching editor
/// (slint-ui gates the message editor on selected_msg_id and the object
/// editor on selected_obj_id with an empty selected_msg_id).
#[derive(Clone, Copy)]
enum Selection<'a> {
    None,
    Object(&'a str),
    Message(&'a str),
    Association(&'a str),
}

// ---------------------------------------------------------------------------
// Label geometry: one owner for every number the canvas draws.
//
// Slint does not measure the message chips any more. Rust computes each chip's
// width from the monospace advance and the collision solver then spaces out
// exactly those boxes, so the layout that was resolved and the layout that is
// painted cannot disagree. That only holds while both sides use these helpers,
// which is why the widths live here rather than in the .slint file.
// ---------------------------------------------------------------------------

/// Height of one label row, in px. Matches the chip height in `MessageLabel`
/// and the angle chip in `AssociationLine`.
const LABEL_H: f64 = 18.0;
/// Pitch between two labels stacked on one association's normal: one row plus
/// a 2px seam, so a clean stack still reads as separate labels.
const LABEL_PITCH: f64 = 20.0;
/// Monospace advance per px of font size for "Atkinson Hyperlegible Mono".
/// 0.6 is the ratio the rendered chips were measured against; it only has to
/// be stable and slightly generous, because the solver treats the box as
/// exclusive space. Being generous costs a little density, being tight makes
/// labels touch.
const MONO_RATIO: f64 = 0.6;
/// Horizontal padding inside a chip, in px.
const CHIP_PAD: f64 = 6.0;
/// Width of the direction chip's glyph box (the arrow is one wide glyph).
const DIR_CHIP_W: f64 = 22.0;
/// Minimum clearance kept between a label and an object rectangle.
const OBJECT_MARGIN: f64 = 4.0;
/// Clearance kept between two labels.
const LABEL_GAP: f64 = 2.0;
/// Distance from the line to the centre of the first angle-chip slot.
const CHIP_FIRST_GAP: f64 = 16.0;
/// How far a label may slide along its association line while resolving
/// collisions. Past this it stops belonging to the line visually.
const MAX_ALONG_RATIO: f64 = 0.38;
/// How far a label may move along the normal. Bounds the solver so a crowded
/// diagram degrades into overlapping labels instead of a spray of chips.
const MAX_NORMAL: f64 = 260.0;

/// Width of a chip holding `text` at `size` px in the canvas monospace font.
fn chip_w(text: &str, size: f64) -> f64 {
    // Grapheme count by char is fine here: the canvas texts are identifiers,
    // sequence numbers and the arrow glyph.
    let chars = text.chars().count() as f64;
    (chars * size * MONO_RATIO + CHIP_PAD).max(size + CHIP_PAD)
}

/// Fold an angle in radians into (-90, 90], so canvas text is never upside
/// down. Two steps rather than a loop, because a loop spins forever on the
/// exact -90 / 180 boundaries.
fn fold_angle_rad(mut a: f64) -> f64 {
    use std::f64::consts::{FRAC_PI_2, PI};
    a = a.rem_euclid(PI);
    if a > FRAC_PI_2 {
        a -= PI;
    }
    a
}

/// A label's home: the association line it hangs off, in canvas coordinates.
/// `ux` runs along the (folded) line, `un` is the line normal the labels stack
/// on. Both are derived from the folded angle, which is the angle Slint
/// rotates by, so an offset here means the same thing in the rendered frame.
#[derive(Clone, Copy, Debug)]
struct LabelFrame {
    mid_x: f64,
    mid_y: f64,
    ux_x: f64,
    ux_y: f64,
    un_x: f64,
    un_y: f64,
    /// Folded angle in radians: what the frame's axes are built from and what
    /// the box maths uses.
    angle: f64,
    angle_deg: f64,
    half_len: f64,
    length: f64,
}

impl LabelFrame {
    fn new(mid_x: f64, mid_y: f64, angle_raw: f64, length: f64) -> Self {
        let angle = fold_angle_rad(angle_raw);
        let (cos, sin) = (angle.cos(), angle.sin());
        Self {
            mid_x,
            mid_y,
            ux_x: cos,
            ux_y: sin,
            un_x: -sin,
            un_y: cos,
            angle,
            angle_deg: angle.to_degrees(),
            half_len: length / 2.0,
            length,
        }
    }

    /// World position of a point given in this frame's (along, normal) offsets.
    fn point(&self, along: f64, normal: f64) -> (f64, f64) {
        (
            self.mid_x + self.ux_x * along + self.un_x * normal,
            self.mid_y + self.ux_y * along + self.un_y * normal,
        )
    }
}

/// A label as the oriented box it actually is: a centre, its two unit axes, and
/// half extents along them. Same-line labels share an angle, so the
/// axis-aligned test on their world boxes is not a clearance test at all - on a
/// 45 degree line it reports a tidy 20px stack as overlapping by more than
/// 70px, and the solver then pays that phantom overlap in real pixels. Keeping
/// the rotation makes a diagonal stack exactly as tight as a horizontal one,
/// and stops labels on differently angled lines from flinging each other to
/// the margins too.
#[derive(Clone, Copy, Debug)]
struct Obb {
    cx: f64,
    cy: f64,
    /// Unit vector along the label's text baseline.
    ax: f64,
    ay: f64,
    /// Unit vector along the label's normal (perpendicular to the text).
    bx: f64,
    by: f64,
    ha: f64,
    hb: f64,
}

impl Obb {
    /// Box of a `w` x `h` label rotated by `angle_rad` at `(cx, cy)`.
    fn rotated(cx: f64, cy: f64, w: f64, h: f64, angle_rad: f64) -> Self {
        Self {
            cx,
            cy,
            ax: angle_rad.cos(),
            ay: angle_rad.sin(),
            bx: -angle_rad.sin(),
            by: angle_rad.cos(),
            ha: w / 2.0,
            hb: h / 2.0,
        }
    }

    /// Half-width of this box measured along an arbitrary unit axis.
    fn radius(&self, lx: f64, ly: f64) -> f64 {
        self.ha * (self.ax * lx + self.ay * ly).abs()
            + self.hb * (self.bx * lx + self.by * ly).abs()
    }

    /// Smallest translation that removes the overlap with `other`, keeping at
    /// least `gap` clear, or None when they already clear.
    ///
    /// Separating-axis theorem: two convex shapes overlap exactly when they
    /// overlap on every candidate axis, and for two rectangles the only
    /// candidates that can give the *minimum* push are the four edge normals.
    /// Pushing along the normal of the shallowest overlap is what keeps a stack
    /// spread down its own line instead of shearing sideways.
    fn min_translation(&self, other: &Obb, gap: f64) -> Option<(f64, f64)> {
        let dx = self.cx - other.cx;
        let dy = self.cy - other.cy;
        let mut best: Option<(f64, f64, f64)> = None; // (overlap, push_x, push_y)
        for &(lx, ly) in &[
            (self.ax, self.ay),
            (self.bx, self.by),
            (other.ax, other.ay),
            (other.bx, other.by),
        ] {
            let d = dx * lx + dy * ly;
            let overlap = self.radius(lx, ly) + other.radius(lx, ly) + gap - d.abs();
            if overlap <= 0.0 {
                return None;
            }
            let dir = if d >= 0.0 { 1.0 } else { -1.0 };
            if best.is_none_or(|(b, _, _)| overlap < b) {
                best = Some((overlap, dir * lx * overlap, dir * ly * overlap));
            }
        }
        best.map(|(_, px, py)| (px, py))
    }

    fn overlaps(&self, other: &Obb, gap: f64) -> bool {
        self.min_translation(other, gap).is_some()
    }

    /// Does this rotated label cover any of the axis-aligned rectangle?
    fn overlaps_rect(&self, x: f64, y: f64, w: f64, h: f64, gap: f64) -> bool {
        Obb::rotated(x + w / 2.0, y + h / 2.0, w, h, 0.0).overlaps(self, gap)
    }
}

/// One label being placed: its box, where it lives, and the two offsets that
/// position it. `along` slides it along the association, `normal` moves it
/// away from the line. `anchor_normal` is where the plain centered stack would
/// put it, which the solver pulls back towards so resolution stays local.
#[derive(Clone, Debug)]
struct LabelPlan {
    /// Message this label belongs to, so selection survives the solve.
    id: String,
    /// Which association's frame positions this label.
    frame: usize,
    /// Total chip-group width, and the two text-driven parts of it that Slint
    /// needs in order to paint the same box.
    w: f64,
    seq_w: f64,
    svc_w: f64,
    angle_rad: f64,
    along: f64,
    normal: f64,
    anchor_normal: f64,
}

impl LabelPlan {
    fn box_(&self, f: &LabelFrame) -> Obb {
        let (cx, cy) = f.point(self.along, self.normal);
        Obb::rotated(cx, cy, self.w, LABEL_H, self.angle_rad)
    }

    /// Clamp an attempted world translation into the frame's allowed range.
    /// Motion along the normal is free (that is the requested "gravity around
    /// the line"); motion along the line is damped, so a label drifts
    /// sideways only when there is nowhere else to go, and never leaves its
    /// line's neighbourhood.
    fn apply(&mut self, f: &LabelFrame, dx: f64, dy: f64) {
        let along_w = dx * f.ux_x + dy * f.ux_y;
        let normal_w = dx * f.un_x + dy * f.un_y;
        let max_along = (f.half_len * MAX_ALONG_RATIO - self.w / 2.0).max(0.0);
        self.along = (self.along + along_w * 0.4).clamp(-max_along, max_along);
        self.normal = (self.normal + normal_w).clamp(-MAX_NORMAL, MAX_NORMAL);
    }
}

/// How many separation passes to run, and how many of them are pure
/// separation. The anchor pull is a soft preference and "labels must not
/// overlap" is the hard one, so the closing passes never pull: a pull that
/// re-created an overlap used to leave the layout parked on a fixed point where
/// the push and the pull balanced, i.e. labels still touching.
const SOLVE_PASSES: usize = 20;
const SOLVE_RELAX_PASSES: usize = 8;

/// Resolve message label collisions. Labels start in the plain per-line stack
/// and are then pushed apart: message against message, then label against
/// object, over a fixed number of passes. Deterministic - no randomness, no
/// dependence on hash order, a fixed iteration count - so the same project
/// always renders the same layout.
///
/// Association lines are deliberately not treated as obstacles: the user's rule
/// is that lines may cross and labels may not.
fn solve_labels(frames: &[LabelFrame], plans: &mut [LabelPlan], objects: &[(f64, f64, f64, f64)]) {
    for pass in 0..SOLVE_PASSES {
        let mut moved = false;

        // Message vs message. `plans` is built in sequence order, so pushing
        // the later label by twice as much as the earlier one keeps the front
        // of a stack stable while its tail makes room.
        for i in 0..plans.len() {
            for j in (i + 1)..plans.len() {
                let fi = plans[i].frame;
                let fj = plans[j].frame;
                let bi = plans[i].box_(&frames[fi]);
                let bj = plans[j].box_(&frames[fj]);
                let Some((dx, dy)) = bj.min_translation(&bi, LABEL_GAP) else {
                    continue;
                };
                plans[i].apply(&frames[fi], -dx / 3.0, -dy / 3.0);
                plans[j].apply(&frames[fj], dx * 2.0 / 3.0, dy * 2.0 / 3.0);
                moved = true;
            }
        }

        // Label vs object: a label must not sit on a box. The push goes out
        // along the cheapest separating axis, which the frame then reads as
        // mostly a move away from the line - the gravity-around-the-line look.
        for p in plans.iter_mut() {
            let fi = p.frame;
            let b = p.box_(&frames[fi]);
            for &(ox, oy, ow, oh) in objects {
                let ob = Obb::rotated(ox + ow / 2.0, oy + oh / 2.0, ow, oh, 0.0);
                let Some((dx, dy)) = b.min_translation(&ob, OBJECT_MARGIN) else {
                    continue;
                };
                p.apply(&frames[fi], dx, dy);
                moved = true;
            }
        }

        if !moved {
            break;
        }

        // Relax back towards the stack anchor, but only after a pass that
        // actually moved something and only in the early passes: this keeps a
        // solved layout perfectly still instead of letting it breathe, and stops
        // the pull canceling out the separation it just paid for.
        if pass >= SOLVE_RELAX_PASSES {
            continue;
        }
        for p in plans.iter_mut() {
            let pull = (p.anchor_normal - p.normal) * 0.2;
            if pull.abs() > 0.01 {
                p.normal = (p.normal + pull).clamp(-MAX_NORMAL, MAX_NORMAL);
            }
        }
    }
}

/// The angle chip's text. Rounding happens here so the solver sizes exactly the
/// string the canvas paints. `round()` keeps the sign of a small negative, which
/// would paint as "-0 deg", so a rounded zero is written as a plain zero.
fn angle_chip_text(angle_deg: f64) -> String {
    let deg = angle_deg.round();
    let deg = if deg == 0.0 { 0.0 } else { deg };
    format!("{deg} deg")
}

/// Offset along `frame`'s normal for its angle chip: the nearest slot that
/// clears this line's labels and every object, trying the requested side first
/// and its opposite second, working outward. Scanning for the first free slot
/// keeps the chip beside its line instead of flinging it to the margin, and it
/// is what stops the chip landing on top of a stack the solver has just moved.
///
/// `preferred_side` is +1 or -1: the plain centered stack used to sit either
/// side of the line, so the caller asks for the side the labels are *not*
/// leaning on.
fn solve_angle_chip(
    frame: &LabelFrame,
    labels: &[Obb],
    objects: &[(f64, f64, f64, f64)],
    preferred_side: f64,
) -> f64 {
    let angle_rad = frame.angle_deg.to_radians();
    let text = angle_chip_text(frame.angle_deg);
    let w = chip_w(&text, 12.0);

    for k in 0..24 {
        let mag = CHIP_FIRST_GAP + k as f64 * LABEL_PITCH;
        for side in [preferred_side, -preferred_side] {
            let offset = side * mag;
            let (cx, cy) = frame.point(0.0, offset);
            let b = Obb::rotated(cx, cy, w, LABEL_H, angle_rad);
            let clear_labels = labels.iter().all(|l| !l.overlaps(&b, LABEL_GAP));
            let clear_objects = objects
                .iter()
                .all(|&(ox, oy, ow, oh)| !b.overlaps_rect(ox, oy, ow, oh, OBJECT_MARGIN));
            if clear_labels && clear_objects {
                return offset;
            }
        }
    }
    // Crowded beyond the search radius: the nearest slot is still the least
    // bad, and one overlapping chip beats a chip far off its line.
    preferred_side * CHIP_FIRST_GAP
}

/// Comma-separated rendering of a field list for the Properties editor:
/// "name" or "name: ty" per entry, matching the wizard's input format.
fn fields_to_edit_string(fields: &[RustField]) -> String {
    fields
        .iter()
        .map(|f| {
            if f.ty.is_empty() {
                f.name.clone()
            } else {
                format!("{}: {}", f.name, f.ty)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Comma-separated rendering of a service list for the Properties editor.
fn services_to_edit_string(services: &[RustService]) -> String {
    services
        .iter()
        .map(|s| s.name.clone())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Parse the Properties editor's attrs input ("name" or "name: ty",
/// comma-separated) into fields. Same grammar as the create wizard.
fn parse_fields_input(input: &str) -> Vec<RustField> {
    input
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|s| {
            let mut parts = s.splitn(2, ':');
            let name = parts.next().unwrap_or("").trim().to_string();
            let ty = parts
                .next()
                .map(|t| t.trim().to_string())
                .unwrap_or_default();
            RustField { name, ty }
        })
        .filter(|f| !f.name.is_empty())
        .collect()
}

/// Parse the Properties editor's services input (comma-separated names).
fn parse_services_input(input: &str) -> Vec<RustService> {
    input
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(RustService::named)
        .collect()
}

/// A sequence number as the requirement writer means it: a dotted path of
/// positive integers, `1`, `3.2`, `1.2.3.4.5.6`. The first component is the
/// number elicited for the requirement; each further component is a
/// clarification or ratification nested under it.
///
/// There is deliberately no depth limit and no maximum component. Requirement
/// specifications are not written to a schema this program gets to constrain,
/// and a parser that silently rejected `1.2.3.4.5.6` would corrupt the very
/// document it is meant to annotate.
fn parse_sequence(s: &str) -> Option<Vec<u32>> {
    let parts: Vec<&str> = s.trim().split('.').collect();
    if parts.is_empty() {
        return None;
    }
    parts
        .iter()
        .map(|p| {
            let p = p.trim();
            // Reject "", "+3", "1_0" and anything non-numeric outright.
            if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            // Reject a leading zero separately, so `01` is not the same requirement
            // as `1`. Uniqueness is checked by string comparison, and a number two
            // spellings share would let two rows claim one identity while both look
            // free. Canonical spelling is what makes the id citable.
            if p.len() > 1 && p.starts_with('0') {
                return None;
            }
            // Bound the magnitude, not just the type. Without a cap, an id at
            // u32::MAX makes `next_sequence_number`'s max_base + 1 wrap in debug and
            // silently hand out a colliding id. A requirement number past a million is
            // a typo or an attack, not a real citation.
            p.parse::<u32>()
                .ok()
                .filter(|n| *n > 0 && *n <= MAX_SEQUENCE_COMPONENT)
        })
        .collect::<Option<Vec<u32>>>()
}

/// Largest accepted component in a dotted requirement id.
const MAX_SEQUENCE_COMPONENT: u32 = 1_000_000;

/// The canonical spelling of a requirement id, or `None` if it is not a valid one.
///
/// Delegates to the lib's [`canonical_spec_number`] so the editor's uniqueness check,
/// the resolver, and the report's identity arithmetic all agree on what one identity
/// is. `parse_sequence` decides validity (positive components, no padding, bounded
/// magnitude); the lib function supplies the spelling.
fn canonical_sequence(s: &str) -> Option<String> {
    parse_sequence(s).map(|_| rs_dma_lib::diagram::canonical_spec_number(s))
}

/// Is `candidate` a well-formed sequence no other message already claims?
/// `skip_id` lets a message keep its own number while being edited.
fn sequence_is_free(proj: &RucdProject, candidate: &str, skip_id: &str) -> bool {
    let Some(canonical) = canonical_sequence(candidate) else {
        return false;
    };
    !proj.messages.iter().any(|m| {
        m.id != skip_id && canonical_sequence(&m.sequence_number).as_deref() == Some(&canonical[..])
    })
}

/// Take a requirement out of the sequence, reporting the row it occupied.
///
/// The row is the point. `Project::messages` order *is* the requirement order, so an
/// undo that only knew the message would have to append it, which restores the set
/// while renumbering everything below. Returning the index here is what lets the
/// history entry carry enough information to be a true inverse.
fn delete_message_at(proj: &mut RucdProject, id: &str) -> Option<(usize, Message)> {
    let index = proj.messages.iter().position(|m| m.id == id)?;
    let removed = proj.messages.remove(index);
    Some((index, removed))
}

/// Undo of `delete_message_at`: put the requirement back on its own row.
///
/// `index` is clamped rather than trusted. A delete followed by a reorder and then an
/// undo is a sequence the user can reach with two clicks, and by then the recorded row
/// may be past the end. Appending is the closest honest position; panicking or dropping
/// the requirement would be worse than putting it somewhere visible.
fn restore_message(proj: &mut RucdProject, msg: Message, index: usize) -> usize {
    let index = index.min(proj.messages.len());
    proj.messages.insert(index, msg);
    index
}

/// Add one service name to a picker list, ignoring blanks and repeats.
///
/// Instance and ingested-type sources can easily name the same service, and two
/// identical rows in a single-selection list would make the highlight ambiguous.
fn push_service_name(names: &mut Vec<String>, candidate: &str) {
    let candidate = candidate.trim();
    if candidate.is_empty() || names.iter().any(|n| n == candidate) {
        return;
    }
    names.push(candidate.to_string());
}

/// Service names the message could legitimately be renamed to.
///
/// "Destination" means `target_object_id`, the receiver of the call, not the far end
/// of the association line. A message stores both of its own endpoints and
/// `is_reversed` only records whether the call runs against the line's drawn
/// direction, so reading `assoc.target_id` here would offer `App`'s services for a
/// message that is calling into `Cache`.
///
/// The instance's own services come first, then the ingested type's as a fallback, so
/// a duck-type drawn before any source was ingested still gets a populated list once
/// the type is known. Order is first-seen, not alphabetical: these lists mirror the
/// order the type declares, and the object editor shows them the same way.
fn destination_service_names(proj: &RucdProject, msg: &Message) -> Vec<String> {
    let mut names = Vec::new();
    let Some(target) = proj.objects.iter().find(|o| o.id == msg.target_object_id) else {
        return names;
    };
    for svc in &target.services {
        push_service_name(&mut names, &svc.name);
    }
    if let Some(ty) = proj
        .ingested_types
        .iter()
        .find(|t| t.name == target.type_name)
    {
        for svc in &ty.services {
            push_service_name(&mut names, &svc.name);
        }
    }
    names
}

/// The question the delete confirmation asks, phrased in the terms the user used to
/// pick the row: its requirement id, the service, and the duck-type it calls.
///
/// "Delete this message?" cannot be answered without looking back at the pane, and
/// the one case where nobody looks back is the one where they click Confirm.
fn delete_confirm_text(proj: &RucdProject, msg: &Message) -> String {
    let receiver = proj
        .objects
        .iter()
        .find(|o| o.id == msg.target_object_id)
        .map(|o| o.name.clone())
        .unwrap_or_else(|| "unknown target".to_string());
    format!(
        "Requirement {} \u{2014} {} \u{2192} {}",
        msg.sequence_number, msg.service_name, receiver
    )
}

/// Allocate the next sequence number for a new message on `assoc_id`.
///
/// The base component is drawn from the whole diagram, never from this line's
/// own message count. Counting per association is what produced three identical
/// `1.1, 2.1, 3.1` stacks on a three-line triangle: the number is a requirement
/// identity, and an identity two messages share identifies neither.
///
/// The leaf starts at 1: a message the user is adding now is a fresh
/// elicitation, and deeper components are what the user types later when that
/// requirement gets clarified. So allocation hands out `N`, `N.1`, `N.1.1`...
/// only as far as the diagram already occupies them.
fn next_sequence_number(proj: &RucdProject) -> String {
    // Largest base component already in use, so new ids never collide with
    // hand-written ones and never reuse a number a spec already cites.
    let max_base = proj
        .messages
        .iter()
        .filter_map(|m| parse_sequence(&m.sequence_number).and_then(|p| p.first().copied()))
        .max()
        .unwrap_or(0);
    // Saturating, so a diagram whose ids already reach the cap cannot wrap the range
    // and hand back a number that is already in use.
    let start = max_base.saturating_add(1);
    let end = start
        .saturating_add(proj.messages.len() as u32)
        .saturating_add(1);
    for base in start..end {
        let candidate = base.to_string();
        if sequence_is_free(proj, &candidate, "") {
            return candidate;
        }
    }
    // Every integer in the window is taken (only reachable with hand-written
    // ids up to the window size). Depth under a fresh leaf is still unique.
    // Every integer in the window is taken. Depth under a fresh leaf is still unique,
    // but the search is bounded: past the cap we stop rather than wrap or spin, and the
    // caller's next edit will be rejected with a reason instead of colliding silently.
    let mut leaf: u32 = 1;
    while leaf <= MAX_SEQUENCE_COMPONENT {
        let candidate = format!("{max_base}.1.{leaf}");
        if sequence_is_free(proj, &candidate, "") {
            return candidate;
        }
        leaf += 1;
    }
    format!("{max_base}.1.{}", MAX_SEQUENCE_COMPONENT + 1)
}

/// Restore the message vector to exactly `order` (by id).
///
/// This does *not* touch `sequence_number`. A reorder is the correction the
/// editor exists for: the writer decides the steps were really 1, 3, 4, 2 and
/// moves the rows. The numbers themselves are the traceability record - the
/// same identifiers a requirements traceability matrix cites from other
/// documents - so rewriting them to `1..N` on every move would silently
/// invalidate that matrix while looking like it had been fixed.
fn apply_message_order(proj: &mut RucdProject, order: &[String]) {
    // One pass to index the requested order, then a key lookup per message. Calling
    // position() inside the comparator made this O(n^2 log n) on a diagram whose whole
    // point is being read top to bottom.
    let mut rank: std::collections::HashMap<&str, usize> =
        std::collections::HashMap::with_capacity(order.len());
    for (i, id) in order.iter().enumerate() {
        rank.entry(id.as_str()).or_insert(i);
    }
    proj.messages
        .sort_by_key(|m| rank.get(m.id.as_str()).copied().unwrap_or(usize::MAX));
}

/// Seconds since the Unix epoch, or 0 if the clock is before/at the epoch or
/// unavailable. A correction timestamped 0 is still a valid audit entry that
/// says "undated"; refusing to record the correction at all would lose the
/// far more important fact that the order was changed.
fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Compose the per-requirement trace stage line, always with its blocker.
///
/// A stage number is never rendered on its own. A bare digit with no reason reads
/// as a grade, and a grade with no way to improve it gets ignored.
fn trace_line_for(msg: &Message) -> String {
    let stage = msg.trace_stage();
    let max = rs_dma_lib::diagram::TraceStage::MAX_NUMBER;
    if stage == rs_dma_lib::diagram::TraceStage::Unrecorded {
        return format!(
            "Trace stage 0/{max} (derived) - next step: {}",
            stage.next_step()
        );
    }
    if stage == rs_dma_lib::diagram::TraceStage::Tested {
        return format!(
            "Trace stage {}/{} (derived) - all references recorded. Nothing here is checked by the tool.",
            stage.number(),
            max
        );
    }
    format!(
        "Trace stage {}/{} (derived) - next step: {}",
        stage.number(),
        max,
        stage.next_step()
    )
}

/// The number this requirement was originally elicited under, so a citation from an
/// older document can still be resolved by eye. Empty when the row never changed
/// identity, which is itself the statement "still its original number".
fn elicited_alias_for(msg: &Message) -> String {
    let alias = msg.trace.elicited_id.trim();
    if alias.is_empty() || alias == msg.sequence_number.trim() {
        return String::new();
    }
    format!("elicited as {alias}")
}

/// The correction audit trail for one requirement, empty when never corrected.
fn trace_history_for(msg: &Message) -> String {
    if msg.trace.revisions.is_empty() {
        return String::new();
    }
    let parts: Vec<String> = msg
        .trace
        .revisions
        .iter()
        .map(|r| format!("{}>{}", r.from_position, r.to_position))
        .collect();
    format!(
        "Order corrected {} time(s): {} - identity {} unchanged",
        msg.trace.revisions.len(),
        parts.join(", "),
        msg.sequence_number
    )
}

/// Which column would raise this requirement's stage, as (field, label, value).
/// Field is 1 source, 2 design ref, 3 test ref, 0 when nothing further is missing.
///
/// The label, the target column and the prefilled value all come from one call, so
/// what the pane offers cannot drift from what the write path stores.
///
/// One field rather than six empty inputs: the staged rule already says which
/// reference matters next, and showing only that is what keeps the pane simple. The
/// rest of the RTM row stays reachable through the disclosure toggle.
fn next_trace_field(msg: &Message) -> (i32, &'static str, String) {
    match msg.trace_stage() {
        rs_dma_lib::diagram::TraceStage::Unrecorded => (1, "Source:", msg.trace.source.clone()),
        rs_dma_lib::diagram::TraceStage::Sourced => {
            (2, "Design ref:", msg.trace.design_ref.clone())
        }
        rs_dma_lib::diagram::TraceStage::Designed => (3, "Test ref:", msg.trace.test_ref.clone()),
        rs_dma_lib::diagram::TraceStage::Tested => (0, "", String::new()),
    }
}

/// The diagram-wide headline, always paired with what holds it down.
///
/// Taking the minimum over rows means one unrecorded requirement pins the whole
/// diagram. The blocker has to travel with the number or the headline just looks
/// like an unexplained bad grade.
fn project_trace_line_for(proj: &RucdProject) -> String {
    let report = proj.trace_report();
    let max = rs_dma_lib::diagram::TraceStage::MAX_NUMBER;
    if report.total == 0 {
        return "Trace stage: no requirements recorded yet".to_string();
    }
    format!(
        "Diagram trace stage {}/{} (derived) - {} of {} hold it there, next: {}",
        report.stage.number(),
        max,
        report.blocking_rows,
        report.total,
        report.stage.next_step()
    )
}

/// Print the ordered traceability table: list position, the requirement
/// identifier, the line it sits on, and whether it has been corrected. Position
/// and identifier are the two columns that must be allowed to disagree, since a
/// correction changes the order without retiring the number.
fn log_traceability(proj: &RucdProject) {
    if proj.messages.is_empty() {
        return;
    }
    let rows: Vec<String> = proj
        .traceability_rows()
        .into_iter()
        .map(|(pos, spec, svc, corrected)| {
            format!(
                "{}:{}]{}{}",
                pos,
                spec,
                svc,
                if corrected { "*" } else { "" }
            )
        })
        .collect();
    let report = proj.trace_report();
    // Never "L{n}": that notation invites a CMMI maturity-level reading, and no
    // appraisal produced this number.
    println!(
        "rust-side: trace stage {}/{} (derived) | {}",
        report.stage.number(),
        rs_dma_lib::diagram::TraceStage::MAX_NUMBER,
        rows.join(" ")
    );
    println!(
        "rust-side:   held at {} by {} row(s), e.g. {}; next step: {}",
        report.stage.number(),
        report.blocking_rows,
        report.blocking_requirement,
        report.stage.next_step()
    );
    if report.coverage.duplicate_ids > 0 {
        println!(
            "rust-side: ⚠ {} requirement identifier(s) shared, affecting {} row(s)",
            report.coverage.duplicate_ids, report.coverage.surplus_rows
        );
    }
    if report.coverage.unnamed_requirements > 0 {
        println!(
            "rust-side: ⚠ {} row(s) have no requirement identifier",
            report.coverage.unnamed_requirements
        );
    }
    if report.coverage.ambiguous_citations > 0 {
        // Wider than a plain duplicate: a row that keeps its old number as an alias can
        // collide with another row's live number, so the dotted ids all look unique
        // while an external citation still resolves to two places.
        println!(
            "rust-side: ⚠ {} citation(s) resolve to more than one row",
            report.coverage.ambiguous_citations
        );
    }
}

/// Move the message `id` by `displacement` positions in the global requirement
/// order (across all associations). `up` moves toward the start of the list.
///
/// A reorder is a *correction*, not a renumbering: the vector order changes, the
/// dotted identities do not, and the move is written into the moved message's
/// revision history so the file records that someone decided the order was wrong
/// and what it was changed from and to. Records one undoable `ReorderMessages`
/// action and re-renders.
fn move_message_by_displacement(
    win: &MainWindow,
    proj: &Rc<RefCell<RucdProject>>,
    hist: &Rc<RefCell<rs_dma_lib::history::History>>,
    sel: &Rc<RefCell<Option<String>>>,
    displacement: i32,
    up: bool,
) {
    let Some(id) = sel.borrow().clone() else {
        println!("rust-side: ⚠ No message selected; nothing to move");
        return;
    };
    let displacement = displacement.max(1) as usize;
    // Compute the new id order without holding a mutable borrow.
    let (old_order, new_order) = {
        let proj_b = proj.borrow();
        let ids: Vec<String> = proj_b.messages.iter().map(|m| m.id.clone()).collect();
        let Some(cur) = ids.iter().position(|x| *x == id) else {
            println!("rust-side: ⚠ Message {} not found; nothing to move", id);
            return;
        };
        let target = if up {
            cur.saturating_sub(displacement)
        } else {
            (cur + displacement).min(ids.len() - 1)
        };
        if target == cur {
            println!("rust-side: • Message {} already at boundary; no move", id);
            return;
        }
        let mut new_ids = ids.clone();
        let moved = new_ids.remove(cur);
        new_ids.insert(target, moved);
        (ids, new_ids)
    };
    let revision = {
        let mut proj_mut = proj.borrow_mut();
        // Reorder only. This deliberately leaves every `sequence_number` alone:
        // the dotted number is the requirement identity an RTM cites from other
        // documents, so it has to survive the move that corrects its order.
        apply_message_order(&mut proj_mut, &new_order);
        // Record the correction against the message that actually moved, at 1-based
        // positions so what lands in the file reads like the on-screen order.
        // Neighbours shift too, but they were not the subject of the decision, and
        // writing a row for each would bury the one change that was made.
        let moved_from = old_order
            .iter()
            .position(|x| *x == id)
            .unwrap_or(usize::MAX);
        let moved_to = new_order
            .iter()
            .position(|x| *x == id)
            .unwrap_or(usize::MAX);
        match proj_mut.record_reorder(&id, moved_from + 1, moved_to + 1, now_unix()) {
            Some(revision) => revision,
            None => {
                // Only reachable if the message disappeared between the borrow above
                // and here. The order has already changed, so the vector stays as it
                // is; skipping the history entry is the safe half, since an undo
                // record with no revision to remove would corrupt the next undo.
                println!("rust-side: ⚠ Requirement {} vanished mid-correction", id);
                return;
            }
        }
    };
    // Record both orders plus the moved id and its revision, so undo restores the
    // old sequence *and* removes the audit entry, while redo reapplies the move and
    // re-adds that entry verbatim (see the undo/redo ReorderMessages arms).
    hist.borrow_mut()
        .push(rs_dma_lib::history::Action::ReorderMessages {
            old_order,
            new_order,
            moved_id: id.clone(),
            revision,
        });
    println!("rust-side: ✓ Corrected order of requirement {}", id);
    log_traceability(&proj.borrow());
    render_all(win, &proj.borrow(), Selection::Message(&id));
}

fn main() {
    println!("rust-side: Rust UML Collaboration Diagram Editor v0.2");
    println!("rust-side: Features: Selection | Editing | Associations | Directory Import");

    // Wayland uses the app id to match the window to its desktop entry, which is
    // how the compositor shows the right icon in the taskbar and window list.
    // Must be set before the window exists.
    let _ = slint::set_xdg_app_id("org.rucd.Editor");

    // Selects the winit backend and installs the focus hook; must run before
    // the component is created.
    let focus_slot = install_titlebar_focus_hook();

    let main_window = MainWindow::new().expect("Failed to create window");

    // Hand the window to the hook so focus changes can reach `window_active`.
    *focus_slot.borrow_mut() = Some(main_window.as_weak());

    // Application state
    let project = Rc::new(RefCell::new(RucdProject::new("Untitled")));
    let history = Rc::new(RefCell::new(rs_dma_lib::history::History::new()));
    let selected_obj_id = Rc::new(RefCell::new(Option::<String>::None));
    let selected_msg_id = Rc::new(RefCell::new(Option::<String>::None));
    let assoc_source_id = Rc::new(RefCell::new(None::<String>));
    // Selected association line. Separate from object and message selection: a
    // message can only be added to a line the user chose, and the chosen line
    // has to stay visibly highlighted so "which one" is never a guess.
    let selected_assoc_id = Rc::new(RefCell::new(None::<String>));
    let ingested_types = Rc::new(RefCell::new(Vec::<RustType>::new()));
    // The file this session belongs to, once opened or saved-as. Save writes here
    // rather than re-deriving a path from the name field: a file opened from
    // ~/notes must not have its edits written to a same-named file elsewhere, and
    // the log must not report "Saved" for a path the user never chose.
    let current_path = Rc::new(RefCell::new(None::<std::path::PathBuf>));
    // Monotonic counters: never reused, reseeded on Open so loaded
    // projects cannot collide with freshly created ids.
    let next_obj_num = Rc::new(RefCell::new(1u32));
    let next_msg_num = Rc::new(RefCell::new(1u32));

    render_all(&main_window, &project.borrow(), Selection::None);

    // === NEW PROJECT ===
    let proj1 = project.clone();
    let sel1 = selected_obj_id.clone();
    let sel_msg1 = selected_msg_id.clone();
    let hist1 = history.clone();
    let assoc_src1 = assoc_source_id.clone();
    let next_obj1 = next_obj_num.clone();
    let next_msg1 = next_msg_num.clone();
    let sel_assoc1 = selected_assoc_id.clone();
    let path1 = current_path.clone();
    let win1 = main_window.clone_strong();
    main_window.on_new_project(move || {
        *proj1.borrow_mut() = RucdProject::new("Untitled");
        // A new diagram has no file yet. Keeping the old path would make the next
        // Save overwrite the file just abandoned.
        *path1.borrow_mut() = None;
        *sel1.borrow_mut() = None;
        *sel_msg1.borrow_mut() = None;
        *sel_assoc1.borrow_mut() = None;
        *assoc_src1.borrow_mut() = None;
        // An armed mode is state about the old diagram. Leaving it on would make
        // the next Message press cancel instead of arm, and the next
        // Association press wait for a second click on a canvas that has none.
        win1.set_creating_message(false);
        win1.set_creating_association(false);
        hist1.borrow_mut().clear();
        *next_obj1.borrow_mut() = 1;
        *next_msg1.borrow_mut() = 1;
        win1.set_project_name("Untitled".into());
        render_all(&win1, &proj1.borrow(), Selection::None);
        println!("rust-side: ✓ New project created");
    });

    // Shared loader: installs a loaded project into all UI state. A struct
    // bundles the state clones so the loader stays under clippy's argument
    // limit and both Open paths (named file, file picker) share one impl.
    struct LoadedState {
        project: Rc<RefCell<RucdProject>>,
        selected_obj_id: Rc<RefCell<Option<String>>>,
        selected_msg_id: Rc<RefCell<Option<String>>>,
        history: Rc<RefCell<rs_dma_lib::history::History>>,
        ingested_types: Rc<RefCell<Vec<RustType>>>,
        next_obj_num: Rc<RefCell<u32>>,
        next_msg_num: Rc<RefCell<u32>>,
        assoc_source_id: Rc<RefCell<Option<String>>>,
        selected_assoc_id: Rc<RefCell<Option<String>>>,
        current_path: Rc<RefCell<Option<std::path::PathBuf>>>,
        win: slint::Weak<MainWindow>,
    }

    impl LoadedState {
        fn install(&self, path: &std::path::Path, loaded: RucdProject) {
            let Some(win) = self.win.upgrade() else {
                return;
            };
            *self.project.borrow_mut() = loaded;
            *self.selected_obj_id.borrow_mut() = None;
            *self.selected_msg_id.borrow_mut() = None;
            *self.selected_assoc_id.borrow_mut() = None;
            *self.assoc_source_id.borrow_mut() = None;
            // Same reasoning as New: a loaded file is a different diagram, so no
            // mode armed against the previous one may survive into it.
            win.set_creating_message(false);
            win.set_creating_association(false);
            self.history.borrow_mut().clear();
            // Reseed counters above every loaded id so new
            // objects/messages never collide with the file.
            let (max_obj, max_msg) = {
                let pr = self.project.borrow();
                let mo = pr
                    .objects
                    .iter()
                    .filter_map(|o| o.id.strip_prefix("obj").and_then(|s| s.parse::<u32>().ok()))
                    .max()
                    .unwrap_or(0);
                let mm = pr
                    .messages
                    .iter()
                    .filter_map(|m| {
                        m.id.strip_prefix("msg_")
                            .and_then(|s| s.parse::<u32>().ok())
                    })
                    .max()
                    .unwrap_or(0);
                (mo, mm)
            };
            *self.next_obj_num.borrow_mut() = max_obj + 1;
            *self.next_msg_num.borrow_mut() = max_msg + 1;
            // Ingested types live in the project, so they survive save/load.
            *self.ingested_types.borrow_mut() = self.project.borrow().ingested_types.clone();
            // Remember which file this is, so Save returns to it instead of
            // inventing a same-named file next to the executable.
            *self.current_path.borrow_mut() = Some(path.to_path_buf());
            let filename = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("Project");
            win.set_project_name(filename.into());
            win.set_diagram_file_name(filename.into());
            render_all(&win, &self.project.borrow(), Selection::None);
            println!("rust-side: \u{2713} Opened: {}", path.display());
        }
    }

    // === OPEN AT STARTUP ===
    // `rucd-editor path/to/diagram.rucd` loads a file straight away. Same result
    // as the toolbar Open, but with no dialog and no name field to type into,
    // which is what scripted verification needs and what a file-manager
    // "Open with" or a shell alias already passes as argv.
    let startup_state = LoadedState {
        project: project.clone(),
        selected_obj_id: selected_obj_id.clone(),
        selected_msg_id: selected_msg_id.clone(),
        history: history.clone(),
        ingested_types: ingested_types.clone(),
        next_obj_num: next_obj_num.clone(),
        next_msg_num: next_msg_num.clone(),
        assoc_source_id: assoc_source_id.clone(),
        selected_assoc_id: selected_assoc_id.clone(),
        current_path: current_path.clone(),
        win: main_window.as_weak(),
    };
    if let Some(arg) = std::env::args().nth(1) {
        let path = std::path::PathBuf::from(&arg);
        if path.is_file() {
            match load_project(&path) {
                Ok(p) => startup_state.install(&path, p),
                Err(e) => println!(
                    "rust-side: \u{2717} Could not open {}: {}",
                    path.display(),
                    e
                ),
            }
        } else {
            // A mistyped path must not silently start an empty session the user
            // then saves over something else.
            println!(
                "rust-side: \u{2717} Ignored argument, no such file: {}",
                arg
            );
        }
    }

    // === OPEN PROJECT ===
    // If the toolbar name field holds an existing <name>.rucd next to the
    // executable, load it directly. Otherwise fall back to the file picker.
    let open_state = LoadedState {
        project: project.clone(),
        selected_obj_id: selected_obj_id.clone(),
        selected_msg_id: selected_msg_id.clone(),
        history: history.clone(),
        ingested_types: ingested_types.clone(),
        next_obj_num: next_obj_num.clone(),
        next_msg_num: next_msg_num.clone(),
        assoc_source_id: assoc_source_id.clone(),
        selected_assoc_id: selected_assoc_id.clone(),
        current_path: current_path.clone(),
        win: main_window.as_weak(),
    };
    let win_open = main_window.clone_strong();
    main_window.on_open_project(move || {
        let name = win_open.get_diagram_file_name().trim().to_string();
        if !name.is_empty() {
            if let Ok(path) = project_path_from_name(&name) {
                if path.exists() {
                    match load_project(&path) {
                        Ok(p) => {
                            open_state.install(&path, p);
                            return;
                        }
                        Err(e) => {
                            println!("rust-side: \u{2717} Load failed: {}", e);
                            return;
                        }
                    }
                }
            }
        }
        // Fallback: native file picker.
        let dialog = rfd::FileDialog::new()
            .add_filter("RUCD", &["rucd", "json"])
            .pick_file();
        if let Some(path) = dialog {
            match load_project(&path) {
                Ok(p) => open_state.install(&path, p),
                Err(e) => println!("rust-side: \u{2717} Load failed: {}", e),
            }
        }
    });

    // === SAVE PROJECT ===
    // Saves to the file this session came from. Only when there is no such file
    // (a New diagram that has never been written) does it fall back to
    // `<name>.rucd` next to the executable, using the toolbar name field and
    // then the project name. No dialog.
    let proj_save = project.clone();
    let path_save = current_path.clone();
    let win_save = main_window.clone_strong();
    main_window.on_save_project(move || {
        let target = path_save.borrow().clone();
        let result = match target {
            Some(path) => save_project(&proj_save.borrow(), &path),
            None => {
                let mut name = win_save.get_diagram_file_name().trim().to_string();
                if name.is_empty() {
                    name = win_save.get_project_name().trim().to_string();
                }
                if name.is_empty() || name == "Untitled" {
                    println!(
                        "rust-side: \u{2717} Save skipped: type a diagram name in the toolbar field first"
                    );
                    return;
                }
                save_project_by_name(&proj_save.borrow(), &name)
            }
        };
        match result {
            Ok(path) => {
                // From now on this is the session's file, so a later Save stays put
                // even if the name field is edited.
                *path_save.borrow_mut() = Some(path.clone());
                win_save.set_diagram_file_name(
                    path.file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("diagram")
                        .into(),
                );
                println!("rust-side: \u{2713} Saved: {}", path.display());
            }
            Err(e) => println!("rust-side: \u{2717} Save failed: {}", e),
        }
    });

    // === SAVE PROJECT AS... ===
    // Native file dialog for choosing an arbitrary location, prefilled with
    // the name typed in the toolbar.
    let proj_saveas = project.clone();
    let path_saveas = current_path.clone();
    let win_saveas = main_window.clone_strong();
    main_window.on_save_project_as(move || {
        let initial = win_saveas.get_diagram_file_name().trim().to_string();
        let initial = if initial.is_empty() {
            "diagram".to_string()
        } else {
            initial
        };
        let dialog = rfd::FileDialog::new()
            .add_filter("RUCD", &["rucd"])
            .set_file_name(format!("{}.rucd", initial))
            .save_file();

        if let Some(path) = dialog {
            match save_project(&proj_saveas.borrow(), &path) {
                Ok(saved) => {
                    // Save As re-homes the session: subsequent Saves go to the
                    // chosen file, not the one originally opened.
                    *path_saveas.borrow_mut() = Some(saved);
                    win_saveas.set_diagram_file_name(
                        path.file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("diagram")
                            .into(),
                    );
                    println!("rust-side: \u{2713} Saved: {}", path.display());
                }
                Err(e) => println!("rust-side: \u{2717} Save failed: {}", e),
            }
        }
    });

    // === UNDO ===
    let hist_undo = history.clone();
    let proj_undo = project.clone();
    let sel_undo = selected_obj_id.clone();
    let sel_msg_undo = selected_msg_id.clone();
    let sel_assoc_undo = selected_assoc_id.clone();
    let win_undo = main_window.clone_strong();
    main_window.on_undo_action(move || {
        let mut hist = hist_undo.borrow_mut();
        if let Some(action) = hist.undo() {
            let mut proj = proj_undo.borrow_mut();
            match action {
                rs_dma_lib::history::Action::CreateDuckType(obj) => {
                    proj.objects.retain(|o| o.id != obj.id);
                    println!("rust-side: ✓ Undo: removed duck-type {}", obj.id);
                }
                rs_dma_lib::history::Action::DeleteDuckType {
                    object,
                    removed_associations,
                    removed_messages,
                } => {
                    proj.objects.push(object);
                    proj.associations.extend(removed_associations);
                    proj.messages.extend(removed_messages);
                    println!("rust-side: ✓ Undo: restored duck-type");
                }
                rs_dma_lib::history::Action::CreateAssociation(assoc) => {
                    proj.associations.retain(|a| a.id != assoc.id);
                    println!("rust-side: ✓ Undo: removed association {}", assoc.id);
                }
                rs_dma_lib::history::Action::DeleteAssociation(assoc) => {
                    proj.associations.push(assoc);
                    println!("rust-side: ✓ Undo: restored association");
                }
                rs_dma_lib::history::Action::CreateMessage(msg) => {
                    proj.messages.retain(|m| m.id != msg.id);
                    println!("rust-side: ✓ Undo: removed message {}", msg.id);
                }
                rs_dma_lib::history::Action::DeleteMessage { message, index } => {
                    // Insert, do not push: the vector order is the requirement order,
                    // so appending here would "restore" the row at the wrong number.
                    let index = restore_message(&mut proj, message, index);
                    println!("rust-side: ✓ Undo: restored message at row {}", index + 1);
                }
                rs_dma_lib::history::Action::MoveDuckType {
                    id, old_x, old_y, ..
                } => {
                    if let Some(obj) = proj.objects.iter_mut().find(|o| o.id == id) {
                        obj.x = old_x;
                        obj.y = old_y;
                        println!("rust-side: ✓ Undo: moved duck-type {} back", id);
                    }
                }
                rs_dma_lib::history::Action::UpdateDuckType { id, old_object, .. } => {
                    if let Some(obj) = proj.objects.iter_mut().find(|o| o.id == id) {
                        *obj = old_object;
                        println!("rust-side: ✓ Undo: restored duck-type {}", id);
                    }
                }
                rs_dma_lib::history::Action::UpdateMessage {
                    id, old_message, ..
                } => {
                    if let Some(msg) = proj.messages.iter_mut().find(|m| m.id == id) {
                        *msg = *old_message;
                        println!("rust-side: ✓ Undo: restored message {}", id);
                    }
                }
                rs_dma_lib::history::Action::ReorderMessages {
                    old_order,
                    moved_id,
                    revision,
                    ..
                } => {
                    apply_message_order(&mut proj, &old_order);
                    // Undo the correction as well as the move, otherwise undoing and
                    // redoing a reorder leaves the audit trail claiming a change that
                    // has been taken back.
                    proj.remove_reorder(&moved_id, &revision);
                    println!("rust-side: ✓ Undo: restored requirement order");
                }
            }
            drop(proj);
            *sel_undo.borrow_mut() = None;
            *sel_msg_undo.borrow_mut() = None;
            // Undo can delete the association that was highlighted, which would
            // otherwise leave the Properties pane describing a line that is gone.
            *sel_assoc_undo.borrow_mut() = None;
            render_all(&win_undo, &proj_undo.borrow(), Selection::None);
        }
    });

    // === REDO ===
    let hist_redo = history.clone();
    let proj_redo = project.clone();
    let sel_redo = selected_obj_id.clone();
    let sel_msg_redo = selected_msg_id.clone();
    let sel_assoc_redo = selected_assoc_id.clone();
    let win_redo = main_window.clone_strong();
    main_window.on_redo_action(move || {
        let mut hist = hist_redo.borrow_mut();
        if let Some(action) = hist.redo() {
            let mut proj = proj_redo.borrow_mut();
            match action {
                rs_dma_lib::history::Action::CreateDuckType(obj) => {
                    proj.objects.push(obj);
                    println!("rust-side: ✓ Redo: restored duck-type");
                }
                rs_dma_lib::history::Action::DeleteDuckType { object, .. } => {
                    proj.objects.retain(|o| o.id != object.id);
                    println!("rust-side: ✓ Redo: removed duck-type {}", object.id);
                }
                rs_dma_lib::history::Action::CreateAssociation(assoc) => {
                    proj.associations.push(assoc);
                    println!("rust-side: ✓ Redo: restored association");
                }
                rs_dma_lib::history::Action::DeleteAssociation(assoc) => {
                    proj.associations.retain(|a| a.id != assoc.id);
                    println!("rust-side: ✓ Redo: removed association {}", assoc.id);
                }
                rs_dma_lib::history::Action::CreateMessage(msg) => {
                    proj.messages.push(msg);
                    println!("rust-side: ✓ Redo: restored message");
                }
                rs_dma_lib::history::Action::DeleteMessage { message, .. } => {
                    proj.messages.retain(|m| m.id != message.id);
                    println!("rust-side: ✓ Redo: removed message {}", message.id);
                }
                rs_dma_lib::history::Action::MoveDuckType {
                    id, new_x, new_y, ..
                } => {
                    if let Some(obj) = proj.objects.iter_mut().find(|o| o.id == id) {
                        obj.x = new_x;
                        obj.y = new_y;
                        println!("rust-side: ✓ Redo: moved duck-type {} forward", id);
                    }
                }
                rs_dma_lib::history::Action::UpdateDuckType { id, new_object, .. } => {
                    if let Some(obj) = proj.objects.iter_mut().find(|o| o.id == id) {
                        *obj = new_object;
                        println!("rust-side: ✓ Redo: updated duck-type {}", id);
                    }
                }
                rs_dma_lib::history::Action::UpdateMessage {
                    id, new_message, ..
                } => {
                    if let Some(msg) = proj.messages.iter_mut().find(|m| m.id == id) {
                        *msg = *new_message;
                        println!("rust-side: ✓ Redo: updated message {}", id);
                    }
                }
                rs_dma_lib::history::Action::ReorderMessages {
                    new_order,
                    moved_id,
                    revision,
                    ..
                } => {
                    apply_message_order(&mut proj, &new_order);
                    // Re-attach the recorded correction itself, not a fresh one: a
                    // redo that restamped the time would rewrite history on every
                    // undo/redo cycle.
                    proj.add_reorder(&moved_id, &revision);
                    println!("rust-side: ✓ Redo: reapplied requirement order");
                }
            }
            drop(proj);
            *sel_redo.borrow_mut() = None;
            *sel_msg_redo.borrow_mut() = None;
            *sel_assoc_redo.borrow_mut() = None;
            render_all(&win_redo, &proj_redo.borrow(), Selection::None);
        }
    });

    // === INGEST RUST DIRECTORY ===
    let proj4 = project.clone();
    let types4 = ingested_types.clone();
    let sel4 = selected_obj_id.clone();
    let sel_msg4 = selected_msg_id.clone();
    let win4 = main_window.clone_strong();
    main_window.on_ingest_sources(move || {
        let dialog = rfd::FileDialog::new().pick_folder();

        if let Some(path) = dialog {
            println!("rust-side: Scanning directory: {}", path.display());
            let types = ingest_rust_sources(&path).unwrap_or_default();
            println!("rust-side: ✓ Found {} types/traits", types.len());

            *types4.borrow_mut() = types;
            *sel4.borrow_mut() = None;
            *sel_msg4.borrow_mut() = None;

            // Persist into the project so Ingest survives Save/Open.
            proj4.borrow_mut().ingested_types = types4.borrow().clone();

            // Update UI with ALL ingested type names (was fixed 4 slots).
            let types_borrow = types4.borrow();
            let names: Vec<SharedString> =
                types_borrow.iter().map(|t| t.name.clone().into()).collect();

            win4.set_ingested_type_names(ModelRc::new(VecModel::from_slice(&names)));
            println!("rust-side: Types available: {}", names.len());
        }
    });

    // === ADD OBJECT (Open 4-Step Wizard) ===
    let win_add = main_window.clone_strong();
    let types_add = ingested_types.clone();
    main_window.on_add_object(move || {
        let types_borrow = types_add.borrow();

        let names: Vec<SharedString> = types_borrow.iter().map(|t| t.name.clone().into()).collect();

        // Reset wizard state to Step 1
        win_add.set_dialog_selected_type("".into());
        win_add.set_dialog_type_input("".into());
        win_add.set_dialog_fields_input("".into());
        win_add.set_dialog_services_input("".into());
        win_add.set_dialog_enums_input("".into());
        win_add.set_dialog_instantiation_name("".into());
        win_add.set_dialog_current_step(0);

        win_add.set_ingested_type_names(ModelRc::new(VecModel::from_slice(&names)));

        win_add.set_show_type_dialog(true);
        println!(
            "rust-side: → Duck-Type wizard opened ({} ingested types available)",
            names.len()
        );
    });

    // === TYPE SELECTION (dynamic: one handler for any ingested type) ===
    let win_sel = main_window.clone_strong();
    let _types_sel = ingested_types.clone();
    main_window.on_ingested_type_selected(move |name| {
        win_sel.set_dialog_selected_type(name);
    });

    // Pre-fill fields/services/enums from the selected ingested type.
    let win_pre = main_window.clone_strong();
    let types_pre = ingested_types.clone();
    main_window.on_prefill_ingested(move |name| {
        let borrowed = types_pre.borrow();
        if let Some(t) = borrowed.iter().find(|t| t.name == name.as_str()) {
            let fields_str = t
                .fields
                .iter()
                .map(|f| {
                    if f.ty.is_empty() {
                        f.name.clone()
                    } else {
                        format!("{}: {}", f.name, f.ty)
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            let services_str = t
                .services
                .iter()
                .map(|s| s.name.clone())
                .collect::<Vec<_>>()
                .join(", ");
            let enums_str = t
                .enums
                .iter()
                .map(|e| format!("{}: {}", e.name, e.variants.join(", ")))
                .collect::<Vec<_>>()
                .join("; ");
            win_pre.set_dialog_fields_input(fields_str.into());
            win_pre.set_dialog_services_input(services_str.into());
            win_pre.set_dialog_enums_input(enums_str.into());
        }
    });

    // === WIZARD NAVIGATION ===
    let win_prev = main_window.clone_strong();
    main_window.on_wizard_previous_step(move || {
        let current = win_prev.get_dialog_current_step();
        if current > 0 {
            win_prev.set_dialog_current_step(current - 1);
        }
    });

    let win_next = main_window.clone_strong();
    main_window.on_wizard_next_step(move || {
        let current = win_next.get_dialog_current_step();
        if current < 4 {
            win_next.set_dialog_current_step(current + 1);
            // Logged so a scripted run can tell "Enter advanced the wizard" from
            // "Enter did nothing", which a screenshot alone cannot prove.
            println!(
                "rust-side: \u{2192} Duck-Type wizard step {} of 5",
                current + 2
            );
        }
    });

    // === DIALOG CANCELLED ===
    let win_cancel = main_window.clone_strong();
    main_window.on_dialog_cancelled(move || {
        win_cancel.set_show_type_dialog(false);
        win_cancel.set_dialog_current_step(0);
        win_cancel.set_dialog_type_input("".into());
        win_cancel.set_dialog_fields_input("".into());
        win_cancel.set_dialog_services_input("".into());
        win_cancel.set_dialog_enums_input("".into());
        win_cancel.set_dialog_instantiation_name("".into());
        win_cancel.set_dialog_selected_type("".into());
        println!("rust-side: ✗ Duck-Type wizard cancelled");
    });

    // === DIALOG CONFIRMED (Create Duck-Type) ===
    let win_confirm = main_window.clone_strong();
    let proj_confirm = project.clone();
    let hist_confirm = history.clone();
    let sel_confirm = selected_obj_id.clone();
    let sel_msg_confirm = selected_msg_id.clone();
    let next_obj_confirm = next_obj_num.clone();
    let types_ingest_for_confirm = ingested_types.clone();

    main_window.on_dialog_confirmed(move || {
        let selected_type = win_confirm.get_dialog_selected_type().to_string();
        let custom_type = win_confirm.get_dialog_type_input().to_string();
        let fields_str = win_confirm.get_dialog_fields_input().to_string();
        let services_str = win_confirm.get_dialog_services_input().to_string();
        let enums_str = win_confirm.get_dialog_enums_input().to_string();
        let inst_name = win_confirm.get_dialog_instantiation_name().to_string();

        // Use custom type if provided, otherwise use selected ingested type
        let final_type_name = if !custom_type.trim().is_empty() {
            custom_type.trim().to_string()
        } else if !selected_type.is_empty() {
            selected_type.clone()
        } else {
            println!("rust-side: ⚠ No type selected or entered");
            return;
        };

        if inst_name.trim().is_empty() {
            println!("rust-side: ⚠ Instantiation name is required");
            return;
        }

        // Parse comma-separated fields ("name" or "name: ty")
        let fields = parse_fields_input(&fields_str);
        let services = parse_services_input(&services_str);

        // Parse enums: groups separated by ';', each "Name: V1, V2".
        // David's bound: variant names only, no discriminants.
        let enums: Vec<RustEnum> = enums_str
            .split(';')
            .map(|g| g.trim().to_string())
            .filter(|g| !g.is_empty())
            .filter_map(|g| {
                let mut parts = g.splitn(2, ':');
                let name = parts.next()?.trim().to_string();
                let variants = parts
                    .next()
                    .map(|v| {
                        v.split(',')
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect()
                    })
                    .unwrap_or_default();
                if name.is_empty() {
                    return None;
                }
                Some(RustEnum { name, variants })
            })
            .collect();

        // Merge with any enums seeded from the ingested type (prefill path puts
        // them into enums_str already, so this is just the wizard-input path).
        let seeded: Vec<RustEnum> = {
            let borrowed = types_ingest_for_confirm.borrow();
            if selected_type.is_empty() {
                Vec::new()
            } else {
                borrowed
                    .iter()
                    .find(|t| t.name == selected_type)
                    .map(|t| t.enums.clone())
                    .unwrap_or_default()
            }
        };
        let mut merged = seeded;
        for e in enums {
            if !merged.iter().any(|m| m.name == e.name) {
                merged.push(e);
            }
        }

        let display_name = format!("{}: {}", inst_name.trim(), final_type_name);

        let obj_num = *next_obj_confirm.borrow_mut();
        *next_obj_confirm.borrow_mut() = obj_num + 1;

        let mut proj_mut = proj_confirm.borrow_mut();
        let row = ((obj_num - 1) / 4) as f64;
        let col = ((obj_num - 1) % 4) as f64;

        let new_obj = ObjectInstantiation {
            id: format!("obj{}", obj_num),
            name: display_name,
            type_name: final_type_name,
            instantiation_name: inst_name.trim().to_string(),
            fields,
            services,
            enums: merged,
            is_trait: false,
            x: 100.0 + (col * 200.0),
            y: 100.0 + (row * 150.0),
            width: 160.0,
            height: 90.0,
        };

        println!("rust-side: ✓ Added duck-type: {}", new_obj.name);
        proj_mut.objects.push(new_obj.clone());
        drop(proj_mut);

        // Push to history for unlimited undo
        {
            let mut hist = hist_confirm.borrow_mut();
            hist.push(rs_dma_lib::history::Action::CreateDuckType(new_obj));
        }

        // Reset wizard state
        win_confirm.set_show_type_dialog(false);
        win_confirm.set_dialog_current_step(0);
        win_confirm.set_dialog_type_input("".into());
        win_confirm.set_dialog_fields_input("".into());
        win_confirm.set_dialog_services_input("".into());
        win_confirm.set_dialog_enums_input("".into());
        win_confirm.set_dialog_instantiation_name("".into());
        win_confirm.set_dialog_selected_type("".into());

        // Auto-layout and render
        layout_objects_internal(&proj_confirm, &hist_confirm);
        // A new object invalidates any message selection: clear it so the
        // pane does not keep a stale editor open.
        *sel_msg_confirm.borrow_mut() = None;
        let sel = sel_confirm.borrow().clone();
        render_all(
            &win_confirm,
            &proj_confirm.borrow(),
            sel.as_deref().map_or(Selection::None, Selection::Object),
        );
    });

    // === ASSOCIATION CREATION (click 2 objects) ===
    let _proj6 = project.clone();
    let assoc_src = assoc_source_id.clone();
    let _sel6 = selected_obj_id.clone();
    let win6a = main_window.clone_strong();
    main_window.on_start_association(move || {
        *assoc_src.borrow_mut() = None;
        win6a.set_creating_association(true);
        println!("rust-side: → Association mode: Click first object, then second object");
    });

    let win6b = main_window.clone_strong();
    let proj6b = project.clone();
    let assoc_src2 = assoc_source_id.clone();
    let sel6b = selected_obj_id.clone();
    let sel_msg6b = selected_msg_id.clone();
    let sel_assoc6b = selected_assoc_id.clone();
    let hist6b = history.clone();
    main_window.on_object_clicked(move |obj_id: slint::SharedString| {
        let id = obj_id.to_string();
        let is_assoc_mode = win6b.get_creating_association();

        if is_assoc_mode {
            let source = assoc_src2.borrow().clone();
            if let Some(source) = source {
                // Second object clicked - create association
                let target = id;
                if source == target {
                    println!("rust-side:  Can't associate object with itself");
                    win6b.set_creating_association(false);
                    *sel6b.borrow_mut() = None;
                    *sel_msg6b.borrow_mut() = None;
                    *sel_assoc6b.borrow_mut() = None;
                    render_all(&win6b, &proj6b.borrow(), Selection::None);
                    return;
                }

                let mut proj_mut = proj6b.borrow_mut();

                // Check if association already exists
                let exists = proj_mut.associations.iter().any(|a| {
                    (a.source_id == source && a.target_id == target)
                        || (a.source_id == target && a.target_id == source)
                });

                if exists {
                    println!(
                        "rust-side: ⚠ Association already exists between {} and {}",
                        source, target
                    );
                    drop(proj_mut);
                    win6b.set_creating_association(false);
                    *sel6b.borrow_mut() = None;
                    *sel_msg6b.borrow_mut() = None;
                    *sel_assoc6b.borrow_mut() = None;
                    render_all(&win6b, &proj6b.borrow(), Selection::None);
                    return;
                }

                let new_assoc = Association {
                    id: format!("assoc_{}_{}", source, target),
                    source_id: source.clone(),
                    target_id: target.clone(),
                };
                proj_mut.associations.push(new_assoc.clone());
                let new_assoc_id = new_assoc.id.clone();
                drop(proj_mut);
                hist6b
                    .borrow_mut()
                    .push(rs_dma_lib::history::Action::CreateAssociation(new_assoc));

                println!("rust-side: ✓ Created association: {} → {}", source, target);
                win6b.set_creating_association(false);
                *assoc_src2.borrow_mut() = None;
                *sel6b.borrow_mut() = None;
                *sel_msg6b.borrow_mut() = None;

                // Keep the line the user just drew highlighted, so the next
                // Message press provably targets it instead of some other one.
                *sel_assoc6b.borrow_mut() = Some(new_assoc_id.clone());
                render_all(
                    &win6b,
                    &proj6b.borrow(),
                    Selection::Association(&new_assoc_id),
                );
            } else {
                // First object clicked
                *assoc_src2.borrow_mut() = Some(id.clone());
                *sel6b.borrow_mut() = Some(id.clone());
                // Object selection is mutually exclusive with message and
                // association selection: drop both.
                *sel_msg6b.borrow_mut() = None;
                *sel_assoc6b.borrow_mut() = None;
                println!("rust-side: → Selected first object: {}", id);

                // Highlight the selected object
                render_all(&win6b, &proj6b.borrow(), Selection::Object(&id));
            }
        } else {
            // Normal selection mode
            *sel6b.borrow_mut() = Some(id.clone());
            // Object selection is mutually exclusive with message and
            // association selection: drop both.
            *sel_msg6b.borrow_mut() = None;
            *sel_assoc6b.borrow_mut() = None;
            println!("rust-side: ✓ Selected object: {}", id);
            render_all(&win6b, &proj6b.borrow(), Selection::Object(&id));
        }
    });

    // === PLACING THE NEXT MESSAGE ON ONE ASSOCIATION ===
    // One routine, two entry points: a click on a line, and a click on a label
    // that already sits on that line. A label is painted at the midpoint of its
    // own association, so it covers exactly the most obvious place to click to
    // target that line. Treating a label click as "not a line click" made
    // adding a second message to a busy line needlessly hard: the label was
    // under the cursor, and clicking it cancelled Message mode.
    let place_message = {
        let proj = project.clone();
        let win = main_window.clone_strong();
        let hist = history.clone();
        let next = next_msg_num.clone();
        let types = ingested_types.clone();
        let sel_assoc = selected_assoc_id.clone();
        let sel_obj = selected_obj_id.clone();
        let sel_msg = selected_msg_id.clone();
        Rc::new(move |assoc_id: &str| {
            let exists = proj.borrow().associations.iter().any(|a| a.id == assoc_id);
            if !exists {
                // Stale model entry: ignore it rather than guess a different line.
                println!(
                    "rust-side: \u{26a0} Association {} not found; ignored",
                    assoc_id
                );
                return;
            }

            let created = create_message_on(&proj, &hist, &next, &types, assoc_id);
            win.set_creating_message(false);
            match created {
                Some(id) => {
                    // The new message is what the user will edit next, so it takes
                    // the selection and the line highlight is released.
                    *sel_msg.borrow_mut() = Some(id.clone());
                    *sel_obj.borrow_mut() = None;
                    *sel_assoc.borrow_mut() = None;
                    render_all(&win, &proj.borrow(), Selection::Message(&id));
                }
                None => {
                    println!(
                        "rust-side: \u{26a0} Association {} vanished before the message was added",
                        assoc_id
                    );
                    *sel_assoc.borrow_mut() = Some(assoc_id.to_string());
                    render_all(&win, &proj.borrow(), Selection::Association(assoc_id));
                }
            }
        })
    };

    // === MESSAGE SELECTION (Properties pane message editor) ===
    let msg_sel_proj = project.clone();
    let msg_sel_win = main_window.clone_strong();
    let sel_msg_sel = selected_msg_id.clone();
    let sel_obj_sel = selected_obj_id.clone();
    let sel_assoc_sel = selected_assoc_id.clone();
    let msg_click_place = place_message.clone();
    main_window.on_message_clicked(move |msg_id: slint::SharedString| {
        let id = msg_id.to_string();

        // While Message mode is armed a label click means "one more here", not
        // "select this one", so it resolves to the label's own association.
        if msg_sel_win.get_creating_message() {
            let owner = message_owner_assoc(&msg_sel_proj.borrow(), &id);
            match owner {
                Some(assoc_id) => {
                    println!(
                        "rust-side: \u{2713} Message clicked in Message mode, targeting {}",
                        assoc_id
                    );
                    msg_click_place(&assoc_id);
                    return;
                }
                None => {
                    println!(
                        "rust-side: \u{26a0} Message {} no longer exists; cleared",
                        id
                    );
                    *sel_msg_sel.borrow_mut() = None;
                    msg_sel_win.set_creating_message(false);
                    render_all(&msg_sel_win, &msg_sel_proj.borrow(), Selection::None);
                    return;
                }
            }
        }

        // Message selection is mutually exclusive with the other two.
        *sel_obj_sel.borrow_mut() = None;
        *sel_assoc_sel.borrow_mut() = None;
        *sel_msg_sel.borrow_mut() = Some(id.clone());
        // Clicking a message also exits any in-progress creation modes so
        // the next canvas click is a plain selection.
        msg_sel_win.set_creating_association(false);
        let proj = msg_sel_proj.borrow();
        if proj.messages.iter().any(|m| m.id == id) {
            println!("rust-side: ✓ Selected message: {}", id);
            render_all(&msg_sel_win, &proj, Selection::Message(&id));
        } else {
            println!("rust-side: ⚠ Message {} no longer exists; cleared", id);
            *sel_msg_sel.borrow_mut() = None;
            render_all(&msg_sel_win, &proj, Selection::None);
        }
    });

    // === APPLY MESSAGE EDIT (service name + direction) ===
    let msg_edit_proj = project.clone();
    let msg_edit_win = main_window.clone_strong();
    let msg_edit_hist = history.clone();
    let sel_msg_edit = selected_msg_id.clone();
    main_window.on_apply_message_edit(move || {
        let Some(id) = sel_msg_edit.borrow().clone() else {
            println!("rust-side: ⚠ No message selected; nothing to apply");
            return;
        };
        let new_service = msg_edit_win.get_msg_edit_service_name().trim().to_string();
        let want_reversed = msg_edit_win.get_msg_edit_reversed();
        let want_id = msg_edit_win.get_msg_edit_sequence_id().trim().to_string();
        let next_field = msg_edit_win.get_msg_trace_next_field();
        let next_value = msg_edit_win.get_msg_edit_next_value().trim().to_string();
        // All six stay editable through the disclosure toggle; the next-step field
        // writes the same column, so both paths must resolve to one value.
        let mut trace_in = rs_dma_lib::diagram::Traceability {
            source: msg_edit_win.get_msg_edit_source().trim().to_string(),
            design_ref: msg_edit_win.get_msg_edit_design_ref().trim().to_string(),
            test_ref: msg_edit_win.get_msg_edit_test_ref().trim().to_string(),
            rationale: msg_edit_win.get_msg_edit_rationale().trim().to_string(),
            owner: msg_edit_win.get_msg_edit_owner().trim().to_string(),
            status: msg_edit_win.get_msg_edit_status().trim().to_string(),
            ..Default::default()
        };
        match next_field {
            1 => trace_in.source = next_value.clone(),
            2 => trace_in.design_ref = next_value.clone(),
            3 => trace_in.test_ref = next_value.clone(),
            // Nothing outstanding: the top stage is reached and no next field exists.
            _ => {}
        }

        // Compute the new message outside any project borrow, then mutate.
        let updated = {
            let proj = msg_edit_proj.borrow();
            let Some(msg) = proj.messages.iter().find(|m| m.id == id) else {
                println!("rust-side: ⚠ Message {} not found; nothing to apply", id);
                return;
            };
            let old = msg.clone();
            let Some(assoc) = proj.associations.iter().find(|a| a.id == old.association_id) else {
                println!("rust-side: ⚠ Association {} of message {} not found", old.association_id, id);
                return;
            };
            let is_reversed = old.source_object_id == assoc.target_id;
            let mut new_message = old.clone();
            new_message.service_name = new_service;

            // Requirement identity. Rejected rather than repaired: the dotted number is
            // a citation other documents rely on, so a bad edit must not silently
            // renumber the row. An unchanged id is the common case and is skipped so no
            // spurious history entry is written.
            let trimmed = want_id.trim();
            if trimmed != old.sequence_number.trim() {
                let Some(canonical) = canonical_sequence(trimmed) else {
                    println!(
                        "rust-side: ⚠ Rejected requirement id {trimmed:?}: use dot-separated positive numbers with no leading zero (e.g. 1, 2.1, 3.2.4)"
                    );
                    // Render first, then write the reason: re-rendering clears the
                    // slot, and the typed id is about to vanish from the field, so the
                    // pane has to say why rather than only the console.
                    render_all(&msg_edit_win, &proj, Selection::Message(&id));
                    msg_edit_win.set_trace_disclaimer(SharedString::from(
                        "Rejected id: use dot-separated positive numbers, no leading zero (1, 2.1, 3.2.4)",
                    ));
                    return;
                };
                if !sequence_is_free(&proj, trimmed, &id) {
                    println!(
                        "rust-side: ⚠ Rejected requirement id {trimmed:?}: another message already uses it"
                    );
                    render_all(&msg_edit_win, &proj, Selection::Message(&id));
                    msg_edit_win.set_trace_disclaimer(SharedString::from(format!(
                        "Rejected id {canonical}: already used by another message"
                    )));
                    return;
                }
                // First change of an original number: keep the ancestor so a citation
                // to the old id still resolves. Never overwritten after that.
                if new_message.trace.elicited_id.trim().is_empty() {
                    new_message.trace.elicited_id = old.sequence_number.trim().to_string();
                }
                new_message.sequence_number = canonical.clone();
                println!(
                    "rust-side: ✓ Requirement id {} -> {canonical} (elicited as {})",
                    old.sequence_number,
                    new_message.trace.elicited_id
                );
            }

            // Record fields, preserving the revision trail which the UI never edits.
            trace_in.revisions = old.trace.revisions.clone();
            trace_in.elicited_id = new_message.trace.elicited_id.clone();
            let before = old.trace_stage();
            new_message.trace = trace_in;
            let after = new_message.trace_stage();
            if after != before {
                println!(
                    "rust-side: ✓ Trace stage {} -> {} (derived)",
                    before.number(),
                    after.number()
                );
            }

            if want_reversed != is_reversed {
                // Flip direction by swapping the endpoints, exactly the
                // inverse of the forward construction in on_add_message.
                std::mem::swap(&mut new_message.source_object_id, &mut new_message.target_object_id);
            }
            (old, new_message)
        };

        {
            let mut proj_mut = msg_edit_proj.borrow_mut();
            if let Some(msg) = proj_mut.messages.iter_mut().find(|m| m.id == id) {
                *msg = updated.1.clone();
            } else {
                println!("rust-side: ⚠ Message {} vanished before apply", id);
                return;
            }
        }
        msg_edit_hist.borrow_mut().push(rs_dma_lib::history::Action::UpdateMessage {
            id: id.clone(),
            old_message: Box::new(updated.0),
            new_message: Box::new(updated.1),
        });
        println!("rust-side: ✓ Updated message {}", id);
        render_all(&msg_edit_win, &msg_edit_proj.borrow(), Selection::Message(&id));
    });

    // === REORDER MESSAGE (global sequence, by displacement notch) ===
    // Moves the selected message `displacement` positions up or down in the
    // whole message list (across all associations), renumbers every message to
    // its new 1-based global position, and records one undoable
    // ReorderMessages action. Up = current - displacement, Down = current +
    // displacement, clamped to the valid range.
    let reorder_proj = project.clone();
    let reorder_win = main_window.clone_strong();
    let reorder_hist = history.clone();
    let sel_reorder = selected_msg_id.clone();
    let up_proj = reorder_proj.clone();
    let up_win = reorder_win.clone_strong();
    let up_hist = reorder_hist.clone();
    let up_sel = sel_reorder.clone();
    main_window.on_move_message_up(move |displacement: i32| {
        move_message_by_displacement(&up_win, &up_proj, &up_hist, &up_sel, displacement, true);
    });
    let down_proj = reorder_proj.clone();
    let down_win = reorder_win.clone_strong();
    let down_hist = reorder_hist.clone();
    let down_sel = sel_reorder.clone();
    main_window.on_move_message_down(move |displacement: i32| {
        move_message_by_displacement(
            &down_win,
            &down_proj,
            &down_hist,
            &down_sel,
            displacement,
            false,
        );
    });
    // The shared bindings above are only used to derive the per-closure
    // clones; drop them so clippy does not flag them as unused.
    drop((reorder_proj, reorder_win, reorder_hist, sel_reorder));

    // === APPLY OBJECT EDIT (attributes + services) ===
    let obj_edit_proj = project.clone();
    let obj_edit_win = main_window.clone_strong();
    let obj_edit_hist = history.clone();
    let sel_obj_edit = selected_obj_id.clone();
    main_window.on_apply_object_edit(move || {
        let Some(id) = sel_obj_edit.borrow().clone() else {
            println!("rust-side: ⚠ No object selected; nothing to apply");
            return;
        };
        let attrs_str = obj_edit_win.get_obj_edit_attrs().to_string();
        let services_str = obj_edit_win.get_obj_edit_services().to_string();

        // Snapshot the old object, then build the new one from the parsed
        // inputs. Geometry, enums and identity stay untouched.
        let (old_object, new_object) = {
            let proj = obj_edit_proj.borrow();
            let Some(obj) = proj.objects.iter().find(|o| o.id == id) else {
                println!("rust-side: ⚠ Object {} not found; nothing to apply", id);
                return;
            };
            let old_object = obj.clone();
            let mut new_object = old_object.clone();
            new_object.fields = parse_fields_input(&attrs_str);
            new_object.services = parse_services_input(&services_str);
            (old_object, new_object)
        };

        {
            let mut proj_mut = obj_edit_proj.borrow_mut();
            if let Some(obj) = proj_mut.objects.iter_mut().find(|o| o.id == id) {
                *obj = new_object.clone();
            } else {
                println!("rust-side: ⚠ Object {} vanished before apply", id);
                return;
            }
        }
        obj_edit_hist
            .borrow_mut()
            .push(rs_dma_lib::history::Action::UpdateDuckType {
                id: id.clone(),
                old_object,
                new_object,
            });
        println!("rust-side: ✓ Updated duck-type {}", id);
        render_all(
            &obj_edit_win,
            &obj_edit_proj.borrow(),
            Selection::Object(&id),
        );
    });

    // === MESSAGE MODE ===
    // Pressing Message no longer creates anything by itself. It arms the mode,
    // every line lights up as a candidate, and the next line click picks the
    // target. That is the fix for a message landing on the wrong association:
    // there is no `associations[0]` default left to land on.
    let msg_proj = project.clone();
    let msg_window = main_window.clone_strong();
    let msg_sel_assoc = selected_assoc_id.clone();
    let msg_place = place_message.clone();

    main_window.on_add_message(move || {
        // A line is needed unless there is exactly one association, in which
        // case there is nothing to disambiguate. Selecting a line first and then
        // pressing Message is the shortest honest path and is handled here too.
        let target = {
            let proj_borrow = msg_proj.borrow();
            message_target_assoc(
                &proj_borrow,
                msg_sel_assoc.borrow().as_deref(),
                msg_window.get_creating_message(),
            )
        };
        match target {
            Ok(assoc_id) => {
                msg_place(&assoc_id);
            }
            Err(reason) => {
                if msg_window.get_creating_message() {
                    // Already armed and still no resolvable target: pressing
                    // Message again cancels. Without this the mode could only be
                    // left by creating a message, so a mis-click trapped the
                    // user with every line highlighted.
                    msg_window.set_creating_message(false);
                    // Keep state and pixels agreeing: rendering Selection::None
                    // while a line id was still stored would leave the model
                    // claiming a highlight the canvas does not show.
                    *msg_sel_assoc.borrow_mut() = None;
                    println!("rust-side: \u{2717} Message mode cancelled");
                    render_all(&msg_window, &msg_proj.borrow(), Selection::None);
                } else {
                    msg_window.set_creating_message(true);
                    println!("rust-side: \u{2192} Message mode: {}", reason);
                    render_all(&msg_window, &msg_proj.borrow(), Selection::None);
                }
            }
        }
    });

    // === ASSOCIATION LINE CLICKED ===
    // Two jobs. Clicking a line always makes it the selected association, which
    // is what makes "which line will this go on" visible. While Message mode is
    // armed the same click also completes that flow.
    let msg_window2 = main_window.clone_strong();
    let msg_proj2 = project.clone();
    let msg_sel_assoc2 = selected_assoc_id.clone();
    let msg_sel_obj2 = selected_obj_id.clone();
    let msg_sel_msg2 = selected_msg_id.clone();
    let msg_place2 = place_message.clone();

    main_window.on_association_line_clicked(move |clicked_id: slint::SharedString| {
        let want_id = clicked_id.to_string();

        if !msg_window2.get_creating_message() {
            *msg_sel_assoc2.borrow_mut() = Some(want_id.clone());
            *msg_sel_obj2.borrow_mut() = None;
            *msg_sel_msg2.borrow_mut() = None;
            println!("rust-side: \u{2713} Selected association: {}", want_id);
            render_all(
                &msg_window2,
                &msg_proj2.borrow(),
                Selection::Association(&want_id),
            );
            return;
        }

        // Armed: the clicked line is the target, validated inside the routine.
        msg_place2(&want_id);
    });

    // === DELETE REQUIREMENT (Properties pane) ===============================
    //
    // Three callbacks rather than one, because the action has to be interruptible:
    // the request opens a confirmation, Confirm performs the delete, Cancel closes
    // the card. A single callback that deleted immediately would make a stray
    // Delete keypress cost a requirement.
    //
    // The id is captured when the card opens, into `pending_delete_id`, and Confirm
    // reads that rather than the live selection. The card asks about one specific
    // requirement, so it has to act on that one: if anything ever moved the
    // selection while the card was up, following the selection would delete a row
    // the user never agreed to lose.
    let pending_delete_id = Rc::new(RefCell::new(None::<String>));

    let del_win_req = main_window.clone_strong();
    let del_proj_req = project.clone();
    let del_sel_msg_req = selected_msg_id.clone();
    let del_id_req = pending_delete_id.clone();

    main_window.on_delete_message_requested(move || {
        let Some(id) = del_sel_msg_req.borrow().clone() else {
            println!("rust-side: \u{26a0} Delete requested with no requirement selected");
            return;
        };
        // Compose the wording from the model before committing to anything, and
        // refuse to open a card about a requirement that is not there. The selection
        // is a stored id, and undo/redo or a sample reload can retire it while it
        // still reads as selected.
        let text = {
            let proj = del_proj_req.borrow();
            match proj.messages.iter().find(|m| m.id == id) {
                Some(msg) => delete_confirm_text(&proj, msg),
                None => {
                    println!(
                        "rust-side: \u{26a0} Delete requested for missing message {}",
                        id
                    );
                    return;
                }
            }
        };
        *del_id_req.borrow_mut() = Some(id.clone());
        // The message branch of `render_all` re-asserts the service list from the
        // model, which is right for a selection change and wrong here: the point of
        // this callback is to keep the pane exactly as the user left it and put a
        // question on top of it.
        del_win_req.set_confirm_delete_text(text.into());
        del_win_req.set_confirm_delete_open(true);
        // Pull focus into the modal. The card swallows clicks, but key events go to
        // whatever item held focus, and that may well be a `TextInput` in the pane the
        // user was editing. Focus here is what makes Escape a reliable dismiss rather
        // than one that only works if the card was opened from the canvas.
        del_win_req.invoke_focus_delete_keys();
        println!("rust-side: \u{2192} Confirm delete requested for {}", id);
    });

    let del_win_cancel = main_window.clone_strong();
    let del_id_cancel = pending_delete_id.clone();
    main_window.on_cancel_delete_message(move || {
        del_win_cancel.set_confirm_delete_open(false);
        del_win_cancel.set_confirm_delete_text("".into());
        *del_id_cancel.borrow_mut() = None;
        println!("rust-side: \u{2717} Delete cancelled");
    });

    let del_win_conf = main_window.clone_strong();
    let del_proj_conf = project.clone();
    let del_hist_conf = history.clone();
    let del_sel_msg_conf = selected_msg_id.clone();
    let del_sel_obj_conf = selected_obj_id.clone();
    let del_sel_assoc_conf = selected_assoc_id.clone();
    let del_id_conf = pending_delete_id.clone();
    main_window.on_confirm_delete_message(move || {
        del_win_conf.set_confirm_delete_open(false);
        del_win_conf.set_confirm_delete_text("".into());
        let Some(id) = del_id_conf.borrow_mut().take() else {
            println!("rust-side: \u{26a0} Confirm delete with no pending requirement");
            return;
        };
        let (index, seq) = {
            let mut proj = del_proj_conf.borrow_mut();
            let Some((index, removed)) = delete_message_at(&mut proj, &id) else {
                println!("rust-side: \u{26a0} Requirement {} gone before delete", id);
                return;
            };
            let seq = removed.sequence_number.clone();
            // Recorded with the index it occupied, so undo puts the row back where it
            // was rather than at the end of the sequence.
            del_hist_conf
                .borrow_mut()
                .push(rs_dma_lib::history::Action::DeleteMessage {
                    message: removed,
                    index,
                });
            (index, seq)
        };
        // No message is selected any more, and the line it was on is gone with it.
        // Leaving either id stored would let a later Apply or reorder act on a row the
        // canvas no longer draws, and would leave the Delete key pointed at nothing.
        *del_sel_msg_conf.borrow_mut() = None;
        *del_sel_obj_conf.borrow_mut() = None;
        *del_sel_assoc_conf.borrow_mut() = None;
        render_all(&del_win_conf, &del_proj_conf.borrow(), Selection::None);
        println!(
            "rust-side: \u{2713} Deleted requirement {} (row {}); undo restores it there",
            seq,
            index + 1
        );
    });

    // Picking a service from the receiver's list. Deliberately does not re-render:
    // `render_all` refills the edit buffer from the model, which would erase the
    // choice before Apply could commit it. The field and the highlight are all that
    // changes, and the model stays untouched until Apply.
    let svc_win = main_window.clone_strong();
    main_window.on_msg_service_selected(move |index: i32| {
        let options = svc_win.get_msg_service_options();
        let Some(i) = usize::try_from(index)
            .ok()
            .filter(|i| *i < options.row_count())
        else {
            return;
        };
        let Some(name) = options.row_data(i) else {
            return;
        };
        svc_win.set_msg_edit_service_name(name.clone());
        svc_win.set_msg_service_index(i as i32);
        println!(
            "rust-side: \u{2192} Service selected: {} (Apply to commit)",
            name
        );
    });

    // === SHOW SAMPLE OBJECTS ===
    let win7 = main_window.clone_strong();
    let proj7 = project.clone();
    let sel7b = selected_obj_id.clone();
    let sel_msg7b = selected_msg_id.clone();
    let sel_assoc7b = selected_assoc_id.clone();
    let hist7 = history.clone();
    let next_msg7 = next_msg_num.clone();
    main_window.on_show_sample(move || {
        let mut pb = proj7.borrow_mut();
        pb.objects.clear();
        pb.associations.clear();
        pb.messages.clear();
        drop(pb);
        // Sample replaces the diagram: stale history would resurrect
        // sample actions into whatever comes next. Reset counters too so
        // later adds never collide with the sample's msg1..msg9 ids.
        hist7.borrow_mut().clear();
        *next_msg7.borrow_mut() = 10;
        {
            let mut pb = proj7.borrow_mut();

            // Create 3 objects in triangle layout
            // Each type carries its own fields, services and enums, and no two
            // types share a member. An empty `vec![]` for all three made the
            // sample a bare header box, so the compartments the renderer supports
            // were never exercised and there was nothing to point a message at.
            // Heights are set close to the compartment-fitted render (34px header
            // plus the rows) because the model height is what drives association
            // endpoints and label frames, while Slint grows the drawn box to fit.
            pb.objects.push(ObjectInstantiation {
                id: "A".into(),
                name: "A: App".into(),
                type_name: "App".into(),
                instantiation_name: "A".into(),
                fields: vec![
                    RustField {
                        name: "session".into(),
                        ty: "SessionToken".into(),
                    },
                    RustField {
                        name: "retry".into(),
                        ty: "u8".into(),
                    },
                ],
                services: vec![
                    RustService::named("submit"),
                    RustService::named("on_result"),
                    RustService::named("invalidate"),
                    RustService::named("on_timeout"),
                ],
                enums: vec![RustEnum {
                    name: "UiState".into(),
                    variants: vec!["Idle".into(), "Pending".into(), "Failed".into()],
                }],
                is_trait: false,
                x: 300.0,
                y: 100.0,
                width: 170.0,
                height: 168.0,
            });
            pb.objects.push(ObjectInstantiation {
                id: "B".into(),
                name: "B: Database".into(),
                type_name: "Database".into(),
                instantiation_name: "B".into(),
                fields: vec![
                    RustField {
                        name: "dsn".into(),
                        ty: "String".into(),
                    },
                    RustField {
                        name: "pool".into(),
                        ty: "Pool".into(),
                    },
                    RustField {
                        name: "timeout_ms".into(),
                        ty: "u64".into(),
                    },
                ],
                services: vec![
                    RustService::named("query"),
                    RustService::named("write_row"),
                    RustService::named("notify"),
                ],
                enums: vec![RustEnum {
                    name: "Isolation".into(),
                    variants: vec![
                        "ReadCommitted".into(),
                        "RepeatableRead".into(),
                        "Serializable".into(),
                    ],
                }],
                is_trait: false,
                x: 100.0,
                y: 400.0,
                width: 170.0,
                height: 184.0,
            });
            pb.objects.push(ObjectInstantiation {
                id: "C".into(),
                name: "C: Cache".into(),
                type_name: "Cache".into(),
                instantiation_name: "C".into(),
                fields: vec![
                    RustField {
                        name: "capacity".into(),
                        ty: "usize".into(),
                    },
                    RustField {
                        name: "ttl".into(),
                        ty: "Duration".into(),
                    },
                ],
                services: vec![
                    RustService::named("get"),
                    RustService::named("put"),
                    RustService::named("evict"),
                ],
                enums: vec![RustEnum {
                    name: "Policy".into(),
                    variants: vec!["Lru".into(), "Lfu".into()],
                }],
                is_trait: false,
                x: 500.0,
                y: 400.0,
                width: 170.0,
                height: 168.0,
            });

            // Create 3 associations: (A,B), (B,C), (C,A)
            pb.associations.push(Association {
                id: "AB".into(),
                source_id: "A".into(),
                target_id: "B".into(),
            });
            pb.associations.push(Association {
                id: "BC".into(),
                source_id: "B".into(),
                target_id: "C".into(),
            });
            pb.associations.push(Association {
                id: "CA".into(),
                source_id: "C".into(),
                target_id: "A".into(),
            });

            // Create 9 messages: 3 per association
            // Nine messages, three per association, but numbered across the whole
            // diagram rather than restarted per line. Per-line counting is what made
            // three separate requirements all claim `1`: a number two messages share
            // traces to neither. The mix of depths also shows the label solver that a
            // one-digit id and a four-digit id are the same kind of object.
            pb.messages.push(sample_message(
                "msg1",
                "AB",
                "1",
                "message1",
                "A",
                "B",
                "Discovery workshop, AP-clerk",
                "Blueprint 4.1",
                "TC-AP-001",
                "D. Marceau",
                "Approved",
                "Clerk must see the PO total before approving.",
            ));
            pb.messages.push(sample_message(
                "msg2",
                "AB",
                "2.1",
                "message2",
                "A",
                "B",
                "Discovery workshop, AP-clerk",
                "Blueprint 4.2",
                "",
                "",
                "Draft",
                "",
            ));
            pb.messages.push(sample_message(
                "msg3", "AB", "3", "message3", "B", "A", "", "", "", "", "", "",
            ));

            pb.messages.push(sample_message(
                "msg4",
                "BC",
                "4",
                "message4",
                "B",
                "C",
                "Policy FIN-AP-003",
                "Blueprint 4.2.1",
                "TC-FIN-AP-003-01",
                "AP lead",
                "In Progress",
                "Three-way match before payment.",
            ));
            pb.messages.push(sample_message(
                "msg5",
                "BC",
                "5.1.2",
                "message5",
                "B",
                "C",
                "Policy FIN-AP-003",
                "Blueprint 4.2.2",
                "",
                "",
                "",
                "",
            ));
            pb.messages.push(sample_message(
                "msg6", "BC", "6", "message6", "C", "B", "", "", "", "", "", "",
            ));

            pb.messages.push(sample_message(
                "msg7",
                "CA",
                "7",
                "message7",
                "C",
                "A",
                "Interview 2026-11-04",
                "",
                "",
                "",
                "",
                "",
            ));
            pb.messages.push(sample_message(
                "msg8",
                "CA",
                "8.3",
                "message8",
                "A",
                "C",
                "Interview 2026-11-04",
                "Blueprint 5.1",
                "TC-CA-014",
                "",
                "",
                "",
            ));
            pb.messages.push(sample_message(
                "msg9",
                "CA",
                "9.2.4.1.3",
                "message9",
                "C",
                "A",
                "Interview 2026-11-04",
                "Blueprint 5.2",
                "TC-CA-015",
                "D. Marceau",
                "Blocked",
                "Deep id proves the parser has no depth limit.",
            ));

            drop(pb);
            *sel7b.borrow_mut() = None;
            *sel_msg7b.borrow_mut() = None;
            *sel_assoc7b.borrow_mut() = None;
            // The sample brings its own lines; an armed mode from the previous
            // diagram would immediately place a message on a sample line the user
            // never chose.
            win7.set_creating_message(false);
            win7.set_creating_association(false);
            render_all(&win7, &proj7.borrow(), Selection::None);
            println!("rust-side: ✓ Sample objects loaded (triangle A-B-C with 9 messages)");
        }
    });

    // === LAYOUT OBJECTS ===
    let win8 = main_window.clone_strong();
    let assoc_src3 = assoc_source_id.clone();
    let sel8 = selected_obj_id.clone();
    let sel_msg8 = selected_msg_id.clone();
    let hist8 = history.clone();
    main_window.on_layout_objects(move || {
        layout_objects_internal(&project, &hist8);
        win8.set_creating_association(false);
        *assoc_src3.borrow_mut() = None;
        // Layout reflows objects; a message selection stays valid but the
        // pane keeps at most one editor, so drop it here.
        *sel_msg8.borrow_mut() = None;
        let sel = sel8.borrow().clone();
        render_all(
            &win8,
            &project.borrow(),
            sel.as_deref().map_or(Selection::None, Selection::Object),
        );
    });

    println!("rust-side: Ready! Features:");
    println!("rust-side:   • Ingest Rust: Scan directory for types");
    println!("rust-side:   • +Object: Add objects with type selection dialog");
    println!("rust-side:   • Association: Click mode, then select source→destination");
    println!("rust-side:   • Message: Click mode, then select association (TODO)");
    println!("rust-side:   • Sample Objects: Demo triangle with 9 messages");

    main_window.run().expect("Event loop error");
}

/// A sample message with its RTM row filled in. Kept positional because twelve
/// arguments read badly; the field order matches the matrix columns so a missing
/// value is obvious rather than silently in the wrong slot.
#[allow(clippy::too_many_arguments)]
fn sample_message(
    id: &str,
    assoc: &str,
    seq: &str,
    svc: &str,
    src: &str,
    tgt: &str,
    source: &str,
    design_ref: &str,
    test_ref: &str,
    owner: &str,
    status: &str,
    rationale: &str,
) -> Message {
    Message {
        id: id.to_string(),
        association_id: assoc.to_string(),
        sequence_number: seq.to_string(),
        service_name: svc.to_string(),
        source_object_id: src.to_string(),
        target_object_id: tgt.to_string(),
        trace: rs_dma_lib::Traceability {
            source: source.to_string(),
            design_ref: design_ref.to_string(),
            test_ref: test_ref.to_string(),
            owner: owner.to_string(),
            status: status.to_string(),
            rationale: rationale.to_string(),
            ..Default::default()
        },
    }
}

/// Build a message on `assoc_id`, record it, and return the new message's id.
/// Shared by both Message-mode entry points (the toolbar shortcut and the line
/// click) so neither can drift from the other.
fn create_message_on(
    proj: &Rc<RefCell<RucdProject>>,
    hist: &Rc<RefCell<rs_dma_lib::history::History>>,
    next_msg: &Rc<RefCell<u32>>,
    ingested: &Rc<RefCell<Vec<RustType>>>,
    assoc_id: &str,
) -> Option<String> {
    let (target_id, source_id) = {
        let p = proj.borrow();
        let assoc = p.associations.iter().find(|a| a.id == assoc_id)?;
        (assoc.target_id.clone(), assoc.source_id.clone())
    };

    // Seed the service from the target's ingested type when there is one, so a
    // fresh message reads as a real call instead of a placeholder.
    let service_name = {
        let p = proj.borrow();
        match p.objects.iter().find(|o| o.id == target_id) {
            Some(obj) => {
                let types = ingested.borrow();
                types
                    .iter()
                    .find(|t| t.name == obj.type_name)
                    .and_then(|t| t.services.first().map(|s| s.name.clone()))
                    .unwrap_or_else(|| "process_request".to_string())
            }
            None => "service_call".to_string(),
        }
    };

    let msg_id = {
        let mut proj_mut = proj.borrow_mut();
        // A whole-diagram allocation, not a per-line count. The number is the
        // requirement's identity, so two lines must never both hand out `1`.
        let seq_num = next_sequence_number(&proj_mut);
        let n = *next_msg.borrow();
        *next_msg.borrow_mut() = n + 1;
        let id = format!("msg_{}", n);
        let new_msg = Message {
            id: id.clone(),
            association_id: assoc_id.to_string(),
            sequence_number: seq_num.clone(),
            service_name: service_name.clone(),
            source_object_id: source_id,
            target_object_id: target_id,
            // A new requirement starts as an identity only. The matrix columns
            // get filled in from the Properties pane; inventing a source here
            // would put words in the elicitation record that nobody said.
            trace: Default::default(),
        };
        proj_mut.messages.push(new_msg.clone());
        // The association id is in the line on purpose: "my message went on the
        // wrong line" is only diagnosable if the log says which line it chose.
        println!(
            "rust-side: \u{2713} Message created: {} \u{2192} {} on {}",
            seq_num, service_name, assoc_id
        );
        Some((id, new_msg))
    }?;
    hist.borrow_mut()
        .push(rs_dma_lib::history::Action::CreateMessage(msg_id.1));
    Some(msg_id.0)
}

/// One association's rendered geometry: identity, its label frame, and the raw
/// (unfolded) angle needed to work out which way the arrow points.
#[derive(Clone)]
struct AssocGeom {
    id: String,
    frame: LabelFrame,
    raw_angle: f64,
    target_id: String,
}

/// Everything `render_all` needs to paint: one frame per association, one solved
/// plan per message, and the per-message display data. Built as one pure
/// function so the layout the canvas renders is the layout the tests can assert
/// on, without a window or a Slint model in sight.
struct LabelLayout {
    object_rects: Vec<(f64, f64, f64, f64)>,
    assocs: Vec<AssocGeom>,
    frames: Vec<LabelFrame>,
    plans: Vec<LabelPlan>,
    /// (association index, sequence text, service text, arrow points left).
    msg_meta: Vec<(usize, SharedString, SharedString, bool)>,
}

impl LabelLayout {
    /// Solved boxes for the labels belonging to association `gi`, in a
    /// deterministic order so the chip scan cannot depend on map iteration.
    fn label_boxes(&self, gi: usize) -> Vec<Obb> {
        let mut boxes: Vec<Obb> = self
            .plans
            .iter()
            .filter(|p| p.frame == gi)
            .map(|p| p.box_(&self.frames[gi]))
            .collect();
        // Every box here shares one rotation, so a plain world sort is both
        // stable and independent of how `plans` happens to be ordered.
        boxes.sort_by(|a, b| {
            a.cy.partial_cmp(&b.cy)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.cx.partial_cmp(&b.cx).unwrap_or(std::cmp::Ordering::Equal))
        });
        boxes
    }

    /// Mean normal-offset of this line's labels: which side of the line the
    /// stack ended up leaning to, and by how much.
    fn lean(&self, gi: usize) -> f64 {
        let here: Vec<f64> = self
            .plans
            .iter()
            .filter(|p| p.frame == gi)
            .map(|p| p.normal)
            .collect();
        if here.is_empty() {
            return 0.0;
        }
        here.iter().sum::<f64>() / here.len() as f64
    }
}

/// Build the label layout for a project: frames from the association endpoints,
/// the plain per-line stack as a starting point, then the collision solve.
fn plan_message_labels(proj: &RucdProject) -> LabelLayout {
    let object_rects: Vec<(f64, f64, f64, f64)> = proj
        .objects
        .iter()
        .map(|o| (o.x, o.y, o.width, o.height))
        .collect();

    let mut assocs: Vec<AssocGeom> = Vec::new();
    for assoc in &proj.associations {
        let Some((src, tgt)) = find_association_endpoints(proj, assoc) else {
            continue;
        };
        let dx = tgt.0 - src.0;
        let dy = tgt.1 - src.1;
        let length = ((dx * dx) + (dy * dy)).sqrt();
        if length == 0.0 {
            // Zero-length line: no direction, so no way to orient a label.
            continue;
        }
        assocs.push(AssocGeom {
            id: assoc.id.clone(),
            frame: LabelFrame::new(
                (src.0 + tgt.0) / 2.0,
                (src.1 + tgt.1) / 2.0,
                dy.atan2(dx),
                length,
            ),
            raw_angle: dy.atan2(dx),
            target_id: assoc.target_id.clone(),
        });
    }
    let frames: Vec<LabelFrame> = assocs.iter().map(|g| g.frame).collect();

    // Labels in sequence order, which is also the order the solver resolves
    // them in: an earlier message keeps its place and a later one makes room,
    // so adding a message never reshuffles the ones above it.
    let mut plans: Vec<LabelPlan> = Vec::new();
    let mut msg_meta: Vec<(usize, SharedString, SharedString, bool)> = Vec::new();
    for (mi, msg) in proj.messages.iter().enumerate() {
        let Some(gi) = assocs.iter().position(|g| g.id == msg.association_id) else {
            continue;
        };
        let g = &assocs[gi];
        // A message runs against its association when its source is the
        // association's target.
        let is_reversed = msg.source_object_id == g.target_id;
        // The label is rotated by the folded line angle (text always upright);
        // the arrow glyph still has to show the true direction. `raw_angle -
        // angle` is a multiple of PI, so its cosine is +/-1 with no wrapping
        // ambiguity: positive means the frame's +x runs source -> target.
        let frame_follows_raw = (g.raw_angle - g.frame.angle).cos() > 0.0;
        let arrow_points_left = if is_reversed {
            frame_follows_raw
        } else {
            !frame_follows_raw
        };

        // Stack index within this association, counting only the messages
        // before it in sequence order.
        let below = proj
            .messages
            .iter()
            .take(mi)
            .filter(|m| m.association_id == msg.association_id)
            .count() as f64;
        let count = proj
            .messages
            .iter()
            .filter(|m| m.association_id == msg.association_id)
            .count() as f64;
        let anchor = (below - (count - 1.0) / 2.0) * LABEL_PITCH;

        let seq_w = chip_w(&msg.sequence_number, 12.0);
        let svc_w = chip_w(&msg.service_name, 12.0);
        plans.push(LabelPlan {
            id: msg.id.clone(),
            frame: gi,
            w: seq_w + svc_w + DIR_CHIP_W,
            seq_w,
            svc_w,
            angle_rad: g.frame.angle,
            along: 0.0,
            normal: anchor,
            anchor_normal: anchor,
        });
        msg_meta.push((
            gi,
            msg.sequence_number.clone().into(),
            msg.service_name.clone().into(),
            arrow_points_left,
        ));
    }
    solve_labels(&frames, &mut plans, &object_rects);

    LabelLayout {
        object_rects,
        assocs,
        frames,
        plans,
        msg_meta,
    }
}

/// Builds the three canvas models and pushes them to the window in one go,
/// then populates the Properties pane for the current selection.
/// The fixed-slot version capped at 10 objects / 5 associations / 9 messages
/// and silently dropped the rest; this renders every item in the project.
fn render_all(window: &MainWindow, proj: &RucdProject, selection: Selection<'_>) {
    let selected_id = match selection {
        Selection::Object(id) => Some(id),
        _ => None,
    };
    // --- Objects (with type compartments) ---
    let selected_assoc = match selection {
        Selection::Association(id) => Some(id),
        _ => None,
    };
    let objects: Vec<CanvasObject> = proj
        .objects
        .iter()
        .map(|obj| {
            let attrs_text = obj
                .fields
                .iter()
                .map(|f| {
                    if f.ty.is_empty() {
                        f.name.clone()
                    } else {
                        format!("{}: {}", f.name, f.ty)
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            let svc_text = obj
                .services
                .iter()
                .map(|s| s.name.clone())
                .collect::<Vec<_>>()
                .join("\n");
            let enum_text = obj
                .enums
                .iter()
                .map(|e| format!("{} {{ {} }}", e.name, e.variants.join(", ")))
                .collect::<Vec<_>>()
                .join("\n");

            CanvasObject {
                id: obj.id.clone().into(),
                name: obj.name.clone().into(),
                type_name: obj.type_name.clone().into(),
                x: obj.x as f32,
                y: obj.y as f32,
                w: obj.width as f32,
                h: obj.height as f32,
                selected: Some(obj.id.as_str()) == selected_id,
                attrs_text: attrs_text.into(),
                svc_text: svc_text.into(),
                enum_text: enum_text.into(),
            }
        })
        .collect();
    window.set_canvas_objects(ModelRc::new(VecModel::from_slice(&objects)));

    // --- Association frames and label layout ---
    // A label's home is its association. The plain stack (centred on the line's
    // midpoint, one row per message along the line normal, earliest first) is
    // only the starting point: `plan_message_labels` pushes labels apart and off
    // the objects while keeping each one near its own line. Slint paints exactly
    // the numbers computed there, so a label cannot drift out from under the box
    // the solver spaced out.
    let layout = plan_message_labels(proj);

    let assocs: Vec<CanvasAssoc> = layout
        .assocs
        .iter()
        .enumerate()
        .map(|(gi, g)| {
            // Solved boxes for this line's labels, so the angle chip can be put
            // clear of them instead of on the fixed pitch the old code assumed.
            let boxes = layout.label_boxes(gi);
            let lean = layout.lean(gi);
            // Put the chip on whichever side of the line the stack is not leaning
            // on; a centred stack has no side, so it gets the conventional one.
            let side = if lean.abs() < 1.0 {
                -1.0
            } else {
                -lean.signum()
            };
            let chip_offset = solve_angle_chip(&g.frame, &boxes, &layout.object_rects, side);
            let text = angle_chip_text(g.frame.angle_deg);
            let chip_w_px = chip_w(&text, 12.0);
            let is_sel = matches!(selection, Selection::Association(id) if id == g.id);
            // In Message mode every other line advertises itself as clickable, so
            // the armed state is visible instead of something to remember.
            let candidate = !is_sel && window.get_creating_message();

            CanvasAssoc {
                id: g.id.clone().into(),
                x: g.frame.mid_x as f32,
                y: g.frame.mid_y as f32,
                len: g.frame.length as f32,
                angle: g.frame.angle_deg as f32,
                sel_state: if is_sel {
                    1
                } else if candidate {
                    2
                } else {
                    0
                },
                chip_text: text.into(),
                chip_w: chip_w_px as f32,
                chip_offset: chip_offset as f32,
            }
        })
        .collect();
    window.set_canvas_assocs(ModelRc::new(VecModel::from_slice(&assocs)));

    let msgs: Vec<CanvasMsg> = layout
        .plans
        .iter()
        .zip(layout.msg_meta.iter())
        .map(|(p, (gi, seq, svc, arrow_left))| {
            let f = layout.frames[*gi];
            let (x, y) = f.point(p.along, p.normal);
            CanvasMsg {
                id: p.id.clone().into(),
                seq: seq.clone(),
                svc: svc.clone(),
                x: x as f32,
                y: y as f32,
                angle: f.angle_deg as f32,
                reversed: *arrow_left,
                selected: matches!(selection, Selection::Message(id) if id == p.id),
                seq_w: p.seq_w as f32,
                svc_w: p.svc_w as f32,
                dir_w: DIR_CHIP_W as f32,
            }
        })
        .collect();
    window.set_canvas_msgs(ModelRc::new(VecModel::from_slice(&msgs)));

    // Properties pane summary for an association selection: the endpoint names
    // and how many messages hang off the line, which is what tells the user the
    // highlighted line is the one a message would land on.
    window.set_selected_assoc_id(selected_assoc.unwrap_or("").into());
    match selected_assoc.and_then(|id| proj.associations.iter().find(|a| a.id == id)) {
        Some(a) => {
            let name = |oid: &str| {
                proj.objects
                    .iter()
                    .find(|o| o.id == oid)
                    .map(|o| o.name.clone())
                    .unwrap_or_else(|| oid.to_string())
            };
            window.set_selected_assoc_label(
                format!("{} -> {}", name(&a.source_id), name(&a.target_id)).into(),
            );
            window.set_selected_assoc_msg_count(
                proj.messages
                    .iter()
                    .filter(|m| m.association_id == a.id)
                    .count() as i32,
            );
        }
        None => {
            window.set_selected_assoc_label("".into());
            window.set_selected_assoc_msg_count(0);
        }
    }

    println!(
        "rust-side: ✓ Rendered {} objects, {} associations, {} messages (no slot caps)",
        objects.len(),
        assocs.len(),
        msgs.len()
    );

    // Update properties panel: exactly one editor is populated at a time.
    // slint-ui shows the message editor iff selected_msg_id != "" and the
    // object editor iff selected_obj_id != "" && selected_msg_id == "".
    //
    // Trace readout is set here rather than per branch. The project headline
    // always exists (an empty diagram says so in words), and the per-requirement
    // fields start cleared so no branch can leave a stage on screen for a message
    // that is no longer selected. Only Selection::Message below fills them.
    window.set_project_trace_line(project_trace_line_for(proj).into());
    // When this render is a refresh of the message already being edited, the Message
    // branch below writes every one of these fields again from the model. Clearing
    // them first drives each two-way-bound TextInput through an empty value, which
    // Slint reads as external text: the caret jumps and the field's undo history is
    // dropped mid-typing. So skip the clears only on that refill path, and let the
    // branch supply the values.
    let refills_message =
        matches!(selection, Selection::Message(sel) if proj.messages.iter().any(|m| m.id == sel));
    if !refills_message {
        window.set_msg_edit_sequence_id("".into());
        window.set_msg_trace_line("".into());
        window.set_msg_trace_history("".into());
        window.set_msg_trace_next_label("".into());
        window.set_msg_edit_next_value("".into());
        window.set_msg_trace_next_field(0);
        window.set_msg_edit_source("".into());
        window.set_msg_edit_design_ref("".into());
        window.set_msg_edit_test_ref("".into());
        window.set_msg_edit_rationale("".into());
        window.set_msg_edit_owner("".into());
        window.set_msg_edit_status("".into());
    }
    // The rejection banner is about one edit attempt, not about the diagram. Without
    // this reset it survives into every later selection, because the note line only
    // checks that *a* message is selected, so a stale "Rejected id" would sit under
    // an unrelated requirement. Rejection paths set it again after this call.
    window.set_trace_disclaimer("Derived stage, not an appraisal".into());
    // The confirmation card is keyed to one message. Any re-render means the
    // selection or the model moved, and a card left open over a different row would
    // delete the wrong requirement on Confirm. Closing here covers every exit at
    // once: click elsewhere, press Escape, undo, load a file.
    window.set_confirm_delete_open(false);
    window.set_confirm_delete_text("".into());
    if !refills_message {
        window.set_msg_service_options(ModelRc::new(VecModel::default()));
        window.set_msg_service_index(-1);
    }
    match selection {
        Selection::None => {
            window.set_selected_obj_id("".into());
            window.set_selected_obj_name("".into());
            window.set_selected_obj_type("".into());
            window.set_selected_msg_id("".into());
            window.set_msg_edit_service_name("".into());
            window.set_msg_edit_reversed(false);
            window.set_msg_edit_sequence(0);
            window.set_msg_edit_new_sequence(0);
            window.set_obj_edit_attrs("".into());
            window.set_obj_edit_services("".into());
            window.set_has_selection(false);
        }
        Selection::Object(sel_id) => {
            // Never leave a stale message editor open next to an object one.
            window.set_selected_msg_id("".into());
            window.set_msg_edit_service_name("".into());
            window.set_msg_edit_reversed(false);
            window.set_msg_edit_sequence(0);
            window.set_msg_edit_new_sequence(0);
            if let Some(obj) = proj.objects.iter().find(|o| o.id == sel_id) {
                window.set_selected_obj_id(obj.id.clone().into());
                window.set_selected_obj_name(obj.name.clone().into());
                window.set_selected_obj_type(obj.type_name.clone().into());
                window.set_selected_obj_trait(obj.is_trait);
                window.set_selected_obj_x(obj.x as f32);
                window.set_selected_obj_y(obj.y as f32);
                window.set_obj_edit_attrs(fields_to_edit_string(&obj.fields).into());
                window.set_obj_edit_services(services_to_edit_string(&obj.services).into());
                window.set_has_selection(true);
            } else {
                // Stale id (deleted object): fall back to the cleared pane.
                window.set_selected_obj_id("".into());
                window.set_selected_obj_name("".into());
                window.set_selected_obj_type("".into());
                window.set_obj_edit_attrs("".into());
                window.set_obj_edit_services("".into());
                window.set_has_selection(false);
            }
        }
        Selection::Message(sel_msg) => {
            // Object editor stays closed while the message editor is open.
            window.set_selected_obj_id("".into());
            window.set_selected_obj_name("".into());
            window.set_selected_obj_type("".into());
            window.set_obj_edit_attrs("".into());
            window.set_obj_edit_services("".into());
            window.set_has_selection(false);
            if let Some(msg) = proj.messages.iter().find(|m| m.id == sel_msg) {
                // Same is_reversed rule the canvas renderer uses: a message
                // runs against its association when its source is the
                // association's target.
                let reversed = proj
                    .associations
                    .iter()
                    .find(|a| a.id == msg.association_id)
                    .is_some_and(|a| msg.source_object_id == a.target_id);
                window.set_selected_msg_id(msg.id.clone().into());
                window.set_msg_edit_service_name(msg.service_name.clone().into());
                window.set_msg_edit_sequence_id(msg.sequence_number.clone().into());
                window.set_msg_trace_line(trace_line_for(msg).into());
                // One identity line: the correction trail, plus the original
                // elicitation number when it differs, so a citation to an old id from
                // a previous document resolves to this row without opening the file.
                let mut identity = trace_history_for(msg);
                let alias = elicited_alias_for(msg);
                if !alias.is_empty() {
                    if !identity.is_empty() {
                        identity.push_str("; ");
                    }
                    identity.push_str(&alias);
                }
                window.set_msg_trace_history(identity.into());
                // The next-step field: label, target column, and current value, all
                // from the same source so what the user sees is what gets written.
                let (field, label, value) = next_trace_field(msg);
                window.set_msg_trace_next_field(field);
                window.set_msg_trace_next_label(label.into());
                window.set_msg_edit_next_value(value.into());
                window.set_msg_edit_source(msg.trace.source.clone().into());
                window.set_msg_edit_design_ref(msg.trace.design_ref.clone().into());
                window.set_msg_edit_test_ref(msg.trace.test_ref.clone().into());
                window.set_msg_edit_rationale(msg.trace.rationale.clone().into());
                window.set_msg_edit_owner(msg.trace.owner.clone().into());
                window.set_msg_edit_status(msg.trace.status.clone().into());
                window.set_msg_edit_reversed(reversed);
                // Service picker: the receiver's own services, with the typed name
                // pre-highlighted when it matches one of them. -1 otherwise, which is
                // the honest state for a message naming something the type lacks.
                let svc_options: Vec<SharedString> = destination_service_names(proj, msg)
                    .iter()
                    .map(|s| s.clone().into())
                    .collect();
                let svc_index = svc_options
                    .iter()
                    .position(|s| s.as_str().trim() == msg.service_name.trim());
                window.set_msg_service_options(ModelRc::new(VecModel::from(svc_options)));
                window.set_msg_service_index(svc_index.map_or(-1, |i| i as i32));
                // Current 1-based global position in the whole message list.
                let pos = proj
                    .messages
                    .iter()
                    .position(|m| m.id == msg.id)
                    .unwrap_or(0);
                window.set_msg_edit_sequence((pos + 1) as i32);
                window.set_msg_edit_new_sequence((pos + 1) as i32);
            } else {
                // Stale id (deleted message): fall back to the cleared pane.
                window.set_selected_msg_id("".into());
                window.set_msg_edit_service_name("".into());
                window.set_msg_edit_reversed(false);
                window.set_msg_edit_sequence(0);
                window.set_msg_edit_new_sequence(0);
            }
        }
        Selection::Association(_) => {
            // An association has no editor of its own; it only highlights its
            // line and fills the summary at the top of the pane, so both
            // editors stay closed.
            window.set_selected_obj_id("".into());
            window.set_selected_obj_name("".into());
            window.set_selected_obj_type("".into());
            window.set_obj_edit_attrs("".into());
            window.set_obj_edit_services("".into());
            window.set_selected_msg_id("".into());
            window.set_msg_edit_service_name("".into());
            window.set_msg_edit_reversed(false);
            window.set_msg_edit_sequence(0);
            window.set_msg_edit_new_sequence(0);
            window.set_has_selection(false);
        }
    }
}

/// Association to place a message on, resolving the current selection.
///
/// A message must have an association chosen by the user. That is the whole
/// point: the old code took `associations[0]`, which is how a message meant for
/// `o40 -> B` landed on `A -> B`. When Message mode is armed and no line is
/// selected yet, a diagram with exactly one association has no ambiguity to
/// resolve, so that line is used; with two or more the user has to say which.
fn message_target_assoc(
    proj: &RucdProject,
    selected_assoc: Option<&str>,
    creating_message: bool,
) -> Result<String, &'static str> {
    // A line only counts as a target if it actually renders. Deleting an object
    // leaves its associations behind in the model with no endpoints, and such a
    // ghost line is invisible and unclickable: selecting it as a message target
    // would fail silently. Checking endpoints here rather than mere membership
    // closes that gap.
    let targetable = |id: &str| {
        proj.associations
            .iter()
            .find(|a| a.id == id)
            .is_some_and(|a| find_association_endpoints(proj, a).is_some())
    };
    if let Some(id) = selected_assoc {
        if targetable(id) {
            return Ok(id.to_string());
        }
    }
    // Checked before the armed/unarmed split: with nothing on the canvas there is
    // no line to select, so telling the user to select one is not actionable.
    if proj.associations.is_empty() {
        return Err("no associations: create one with Association first");
    }
    if creating_message {
        // Same rule for the unambiguous single-line case: a line with no
        // endpoints is not a place a label can go.
        if proj.associations.len() == 1 && targetable(&proj.associations[0].id) {
            return Ok(proj.associations[0].id.clone());
        }
        return Err("select the association line to place the message on");
    }
    Err("select an association line first")
}

/// The association a message label belongs to, if the message still exists.
///
/// Used when a label is clicked while Message mode is armed: the label's own
/// association is the line the user was aiming at, so it becomes the target.
/// Returns `None` for a stale model entry, which the caller must not turn into a
/// guess about some other line.
fn message_owner_assoc(proj: &RucdProject, msg_id: &str) -> Option<String> {
    proj.messages
        .iter()
        .find(|m| m.id == msg_id)
        .map(|m| m.association_id.clone())
}

fn find_association_endpoints(
    proj: &RucdProject,
    assoc: &Association,
) -> Option<((f64, f64), (f64, f64))> {
    let src = proj.objects.iter().find(|o| o.id == assoc.source_id)?;
    let tgt = proj.objects.iter().find(|o| o.id == assoc.target_id)?;

    let src_center = (src.x + src.width / 2.0, src.y + src.height / 2.0);
    let tgt_center = (tgt.x + tgt.width / 2.0, tgt.y + tgt.height / 2.0);

    Some((src_center, tgt_center))
}

fn layout_objects_internal(
    project: &Rc<RefCell<RucdProject>>,
    history: &Rc<RefCell<rs_dma_lib::history::History>>,
) {
    // Snapshot before mutating so Layout is undoable (T5a).
    let before: Vec<(String, f64, f64)> = {
        let proj = project.borrow();
        if proj.objects.is_empty() {
            println!("rust-side:  No objects to layout");
            return;
        }
        proj.objects
            .iter()
            .map(|o| (o.id.clone(), o.x, o.y))
            .collect()
    };

    // Canvas geometry mirrors MainWindow in mainwindow.slint:
    // canvas_width  = 1200 - properties_width(320) - divider(6) - scrollbar(20)
    // canvas_height = 750  - toolbar_height(50)    - scrollbar(20)
    let canvas = rs_dma_lib::layout::Canvas::new(854.0, 680.0, 40.0);

    let count = before.len();
    {
        let mut proj_mut = project.borrow_mut();
        rs_dma_lib::layout::apply_equal_gravity(&mut proj_mut.objects, canvas);
    }

    // One MoveDuckType per object that actually moved; the undo handler
    // already restores old_x/old_y and redo re-applies new_x/new_y.
    let after: Vec<(String, f64, f64)> = {
        let proj = project.borrow();
        proj.objects
            .iter()
            .map(|o| (o.id.clone(), o.x, o.y))
            .collect()
    };
    let mut hist = history.borrow_mut();
    for (id, old_x, old_y) in &before {
        if let Some((_, new_x, new_y)) = after.iter().find(|(aid, _, _)| aid == id) {
            if (new_x - old_x).abs() > f64::EPSILON || (new_y - old_y).abs() > f64::EPSILON {
                hist.push(rs_dma_lib::history::Action::MoveDuckType {
                    id: id.clone(),
                    old_x: *old_x,
                    old_y: *old_y,
                    new_x: *new_x,
                    new_y: *new_y,
                });
            }
        }
    }

    println!(
        "rust-side: ✓ Layout: {} objects, equal-gravity n-body simulation",
        count
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Associations need real endpoint objects to be placeable, so the helper
    /// builds a project the resolver treats as live rather than an id list that
    /// would all be ghost lines.
    fn proj_with_assocs(ids: &[&str]) -> RucdProject {
        let mut p = RucdProject::new("test");
        p.objects = vec![obj("A", 100.0, 100.0), obj("B", 400.0, 300.0)];
        p.associations = ids
            .iter()
            .map(|id| Association {
                id: id.to_string(),
                source_id: "A".to_string(),
                target_id: "B".to_string(),
            })
            .collect();
        p
    }

    // --- Bug 1: which association a message goes on -------------------------

    #[test]
    fn selected_association_wins_over_everything() {
        let p = proj_with_assocs(&["a1", "a2", "a3"]);
        // The selection is honoured both armed and unarmed, and is not the first
        // association, which is exactly the case the old code got wrong.
        assert_eq!(
            message_target_assoc(&p, Some("a2"), false),
            Ok("a2".to_string())
        );
        assert_eq!(
            message_target_assoc(&p, Some("a3"), true),
            Ok("a3".to_string())
        );
    }

    #[test]
    fn no_selection_never_falls_back_to_the_first_association() {
        let p = proj_with_assocs(&["a1", "a2"]);
        assert!(message_target_assoc(&p, None, false).is_err());
        assert!(message_target_assoc(&p, None, true).is_err());
    }

    #[test]
    fn single_association_is_unambiguous_when_armed() {
        let p = proj_with_assocs(&["only"]);
        assert_eq!(message_target_assoc(&p, None, true), Ok("only".to_string()));
        // Unarmed still asks for an explicit selection, so the highlight and the
        // target can never disagree.
        assert!(message_target_assoc(&p, None, false).is_err());
    }

    #[test]
    fn empty_and_stale_targets_error_instead_of_guessing() {
        let empty = proj_with_assocs(&[]);
        assert!(message_target_assoc(&empty, None, true).is_err());
        assert!(message_target_assoc(&empty, Some("gone"), true).is_err());
        // An empty canvas says what to do about it, and says it whether or not
        // Message mode is armed: "select a line" is not actionable when there is
        // no line to select.
        assert_eq!(
            message_target_assoc(&empty, None, true).err(),
            Some("no associations: create one with Association first")
        );
        assert_eq!(
            message_target_assoc(&empty, None, false).err(),
            Some("no associations: create one with Association first")
        );
        let p = proj_with_assocs(&["a1", "a2"]);
        // A selection pointing at a deleted line must not silently take a2.
        assert!(message_target_assoc(&p, Some("deleted"), true).is_err());
    }

    #[test]
    fn ghost_association_without_endpoints_is_not_a_target() {
        // Deleting an object leaves its associations behind with a dangling
        // endpoint. Such a line is not drawn, so it must not be chosen as the
        // message target either - that would drop a label into nowhere.
        let mut p = proj_with_assocs(&["only"]);
        p.objects.retain(|o| o.id != "B");
        assert!(message_target_assoc(&p, Some("only"), true).is_err());
        assert!(message_target_assoc(&p, None, true).is_err());
    }

    // --- Bug 2: label placement --------------------------------------------

    fn h_frame(len: f64) -> LabelFrame {
        LabelFrame::new(400.0, 300.0, 0.0, len)
    }

    fn plan(id: &str, frame: usize, w: f64, normal: f64) -> LabelPlan {
        LabelPlan {
            id: id.to_string(),
            frame,
            w,
            seq_w: w / 3.0,
            svc_w: w / 3.0,
            angle_rad: 0.0,
            along: 0.0,
            normal,
            anchor_normal: normal,
        }
    }

    #[test]
    fn folded_angle_never_flips_text() {
        use std::f64::consts::PI;
        for deg in [
            -270.0_f64, -180.0, -135.0, -90.0, 0.0, 90.0, 91.0, 135.0, 180.0, 270.0, 359.0,
        ] {
            let folded = fold_angle_rad(deg.to_radians());
            assert!(
                folded > -PI / 2.0 - 1e-9 && folded <= PI / 2.0 + 1e-9,
                "{deg} -> {folded}"
            );
            // Folding preserves the line direction, modulo a half turn.
            let raw = deg.to_radians();
            let dot = raw.cos() * folded.cos() + raw.sin() * folded.sin();
            assert!(dot.abs() > 0.9999, "{deg} changed direction: {dot}");
        }
    }

    #[test]
    fn labels_stacked_on_one_line_get_separated() {
        let frames = [h_frame(400.0)];
        // Three labels dropped on top of each other: a degenerate stack the old
        // pitch-based layout produced whenever two lines shared a midpoint.
        let mut plans = [
            plan("m1", 0, 120.0, 0.0),
            plan("m2", 0, 120.0, 0.0),
            plan("m3", 0, 120.0, 0.0),
        ];
        solve_labels(&frames, &mut plans, &[]);

        for i in 0..plans.len() {
            for j in (i + 1)..plans.len() {
                let bi = plans[i].box_(&frames[0]);
                let bj = plans[j].box_(&frames[0]);
                assert!(
                    !bi.overlaps(&bj, 0.0),
                    "{} and {} still overlap: {:?}",
                    plans[i].id,
                    plans[j].id,
                    (bi, bj)
                );
            }
        }
    }

    #[test]
    fn labels_are_pushed_off_object_rectangles() {
        let frames = [h_frame(400.0)];
        let objects = [(330.0, 280.0, 140.0, 60.0)];
        let mut plans = [plan("m1", 0, 100.0, 0.0)];
        solve_labels(&frames, &mut plans, &objects);

        let b = plans[0].box_(&frames[0]);
        for (ox, oy, ow, oh) in objects {
            assert!(
                !b.overlaps_rect(ox, oy, ow, oh, 0.0),
                "label {:?} still sits on object {:?}",
                b,
                (ox, oy, ow, oh)
            );
        }
    }

    #[test]
    fn solver_is_deterministic_and_stays_in_bounds() {
        let frames = [h_frame(400.0), LabelFrame::new(400.0, 300.0, 1.1, 380.0)];
        let objects = [(300.0, 250.0, 120.0, 60.0), (480.0, 300.0, 120.0, 60.0)];
        let build = || {
            vec![
                plan("m1", 0, 110.0, 0.0),
                plan("m2", 1, 90.0, 0.0),
                plan("m3", 0, 140.0, 20.0),
                plan("m4", 1, 70.0, -20.0),
            ]
        };
        let mut a = build();
        let mut b = build();
        solve_labels(&frames, &mut a, &objects);
        solve_labels(&frames, &mut b, &objects);
        for (x, y) in a.iter().zip(b.iter()) {
            assert_eq!((x.along, x.normal), (y.along, y.normal), "{} drifted", x.id);
            assert!(x.normal.abs() <= MAX_NORMAL + 1e-6);
            let max_along = (frames[x.frame].half_len * MAX_ALONG_RATIO - x.w / 2.0).max(0.0);
            assert!(
                x.along.abs() <= max_along + 1e-6,
                "{} slid off its line",
                x.id
            );
        }
    }

    #[test]
    fn already_spaced_labels_do_not_move() {
        let frames = [h_frame(400.0)];
        // A clean stack is the common case: the solver must be a no-op on it, or
        // adding a message reshuffles labels the user has already read.
        let mut plans = [
            plan("m1", 0, 100.0, -LABEL_PITCH),
            plan("m2", 0, 100.0, 0.0),
            plan("m3", 0, 100.0, LABEL_PITCH),
        ];
        let before: Vec<(f64, f64)> = plans.iter().map(|p| (p.along, p.normal)).collect();
        solve_labels(&frames, &mut plans, &[]);
        let after: Vec<(f64, f64)> = plans.iter().map(|p| (p.along, p.normal)).collect();
        assert_eq!(before, after);
    }

    fn obj(id: &str, x: f64, y: f64) -> ObjectInstantiation {
        ObjectInstantiation {
            id: id.to_string(),
            name: format!("{id}: T"),
            type_name: "T".to_string(),
            instantiation_name: id.to_string(),
            fields: vec![],
            services: vec![],
            enums: vec![],
            is_trait: false,
            x,
            y,
            width: 150.0,
            height: 80.0,
        }
    }

    fn msg(id: &str, assoc: &str, seq: &str, svc: &str, src: &str, tgt: &str) -> Message {
        Message {
            id: id.to_string(),
            association_id: assoc.to_string(),
            sequence_number: seq.to_string(),
            service_name: svc.to_string(),
            source_object_id: src.to_string(),
            target_object_id: tgt.to_string(),
            trace: Default::default(),
        }
    }

    /// The reported bug shape: three objects in a triangle, two associations
    /// that share an endpoint, and several messages whose plain centred stacks
    /// land on top of each other. Asserted through `plan_message_labels`, i.e.
    /// the same function the canvas renders from, so the test cannot drift away
    /// from what is actually drawn.
    fn triangle_project() -> RucdProject {
        let mut p = RucdProject::new("triangle");
        p.objects = vec![
            obj("A", 300.0, 100.0),
            obj("B", 100.0, 400.0),
            obj("C", 520.0, 400.0),
        ];
        p.associations = vec![
            Association {
                id: "ab".into(),
                source_id: "A".into(),
                target_id: "B".into(),
            },
            Association {
                id: "bc".into(),
                source_id: "B".into(),
                target_id: "C".into(),
            },
            Association {
                id: "ca".into(),
                source_id: "C".into(),
                target_id: "A".into(),
            },
        ];
        p.messages = vec![
            msg("m1", "ab", "1", "open", "A", "B"),
            msg("m2", "ab", "2", "query", "A", "B"),
            msg("m3", "ab", "3", "reply", "B", "A"),
            msg("m4", "bc", "4", "commit", "B", "C"),
            msg("m5", "bc", "5", "notify", "B", "C"),
            msg("m6", "ca", "6", "close", "C", "A"),
        ];
        p
    }

    #[test]
    fn real_project_layout_has_no_overlapping_labels() {
        let p = triangle_project();
        let layout = plan_message_labels(&p);
        assert_eq!(
            layout.plans.len(),
            p.messages.len(),
            "a message lost its label"
        );

        for i in 0..layout.plans.len() {
            for j in (i + 1)..layout.plans.len() {
                let bi = layout.plans[i].box_(&layout.frames[layout.plans[i].frame]);
                let bj = layout.plans[j].box_(&layout.frames[layout.plans[j].frame]);
                assert!(
                    !bi.overlaps(&bj, 0.0),
                    "{} and {} overlap: {:?} vs {:?}",
                    layout.plans[i].id,
                    layout.plans[j].id,
                    bi,
                    bj
                );
            }
        }
    }

    #[test]
    fn real_project_layout_keeps_labels_off_objects() {
        let p = triangle_project();
        let layout = plan_message_labels(&p);
        for plan in &layout.plans {
            let b = plan.box_(&layout.frames[plan.frame]);
            for o in &p.objects {
                assert!(
                    !b.overlaps_rect(o.x, o.y, o.width, o.height, 0.0),
                    "{} overlaps {}: box {:?}, object ({}, {}, {}, {})",
                    plan.id,
                    o.id,
                    b,
                    o.x,
                    o.y,
                    o.width,
                    o.height
                );
            }
        }
    }

    #[test]
    fn real_project_layout_keeps_labels_near_their_own_line() {
        let p = triangle_project();
        let layout = plan_message_labels(&p);
        for plan in &layout.plans {
            let f = &layout.frames[plan.frame];
            // Distance from the label centre to its own line, which is exactly
            // `normal` in the line's frame. A label that had to travel to the
            // far side of the diagram would read as belonging to nothing.
            assert!(
                plan.normal.abs() <= MAX_NORMAL,
                "{} escaped its line: {}",
                plan.id,
                plan.normal
            );
            let (cx, cy) = f.point(plan.along, plan.normal);
            let (dx, dy) = (cx - f.mid_x, cy - f.mid_y);
            assert!(
                (dx * dx + dy * dy).sqrt() <= f.half_len + MAX_NORMAL,
                "{} is nowhere near its line's midpoint",
                plan.id
            );
        }
    }

    #[test]
    fn adding_a_message_does_not_move_the_earlier_ones() {
        let p = triangle_project();
        let before = plan_message_labels(&p);
        let mut p2 = triangle_project();
        p2.messages.push(msg("m7", "ca", "7", "log", "C", "A"));
        let after = plan_message_labels(&p2);

        // The first five labels are the ones the user was already reading. The
        // sixth is on the same line as the new one, so it may shift; the rest
        // must not, or adding a message reshuffles the whole diagram.
        let moved: Vec<&str> = before
            .plans
            .iter()
            .zip(after.plans.iter())
            .filter(|(b, a)| (b.along, b.normal) != (a.along, a.normal))
            .map(|(b, _)| b.id.as_str())
            .collect();
        assert!(
            !moved.contains(&"m1") && !moved.contains(&"m2") && !moved.contains(&"m4"),
            "early labels moved when a message was appended: {moved:?}"
        );
    }

    #[test]
    fn arrow_direction_matches_the_message_source() {
        let p = triangle_project();
        let layout = plan_message_labels(&p);
        // m1 runs A -> B along an A -> B association: forward. m3 runs B -> A on
        // the same line: reversed. Their arrows have to disagree, or the glyph
        // is lying about one of them.
        let dir = |id: &str| {
            let i = layout.plans.iter().position(|p_| p_.id == id).unwrap();
            layout.msg_meta[i].3
        };
        assert_ne!(dir("m1"), dir("m3"), "reversed message kept the same arrow");
    }

    #[test]
    fn layout_ignores_messages_whose_association_is_gone() {
        let mut p = triangle_project();
        p.messages.push(msg("mX", "nope", "9", "x", "A", "B"));
        let layout = plan_message_labels(&p);
        // It is dropped rather than parked on an arbitrary line, which is the
        // same class of bug as putting a message on associations[0].
        assert_eq!(layout.plans.len(), 6);
        assert!(!layout.plans.iter().any(|x| x.id == "mX"));
    }

    #[test]
    fn chip_width_grows_with_text_and_never_collapses() {
        let short = chip_w("1", 12.0);
        let long = chip_w("do_request", 12.0);
        assert!(long > short);
        assert!(
            chip_w("", 12.0) >= 12.0,
            "an empty chip must still be tappable"
        );
    }

    #[test]
    fn angle_chip_text_rounds_to_the_painted_value() {
        assert_eq!(angle_chip_text(44.6), "45 deg");
        assert_eq!(angle_chip_text(-0.4), "0 deg");
    }

    #[test]
    fn angle_chip_scans_to_a_free_slot() {
        let frame = h_frame(400.0);
        // One wide band across the line: every slot within 80px of it is
        // blocked (70 half-height + 9 half chip + 2 gap), so the nearest free
        // slot is the 96px one. Scanning has to reach it rather than give up.
        // One wide band across the line, expressed as a rotated box lying
        // flat on it (the same shape the solver produces for a real label).
        let labels = vec![Obb::rotated(400.0, 300.0, 1000.0, 140.0, 0.0)];
        let off = solve_angle_chip(&frame, &labels, &[], -1.0);
        assert!(off < 0.0, "chip crossed to the other side: {off}");
        assert!(
            off.abs() > 81.0 && off.abs() <= 101.0,
            "chip did not scan to the first free slot: {off}"
        );
        // With nothing in the way it keeps the nearest slot.
        assert_eq!(solve_angle_chip(&frame, &[], &[], -1.0), -CHIP_FIRST_GAP);
    }

    #[test]
    fn a_clicked_label_targets_its_own_association_not_the_first_one() {
        // A label sits on the midpoint of its own line, so clicking a label while
        // Message mode is armed means "one more on that line". The lookup must
        // return the owning association even when it is not associations[0].
        let mut p = triangle_project();
        // `bc` is not associations[0], so resolving to it proves no index-0 default.
        p.messages.push(msg("m_last", "bc", "6", "ping", "B", "C"));
        assert_ne!(p.associations[0].id, "bc");
        assert_eq!(
            message_owner_assoc(&p, "m_last").as_deref(),
            Some("bc"),
            "label click must resolve to the line it belongs to"
        );
        // A stale label id resolves to nothing rather than to some other line.
        assert_eq!(message_owner_assoc(&p, "msg_ghost"), None);
    }

    #[test]
    fn selecting_the_newest_line_wins_and_no_selection_still_refuses_to_guess() {
        // The handoff repro, one step further: once the label click has resolved
        // to `bc`, the resolver must keep choosing `bc` and never drift back to
        // the older `ab`, and it must still refuse to pick anything when no line
        // is selected.
        let p = triangle_project();
        let owner = message_owner_assoc(&p, "m4").expect("fixture label exists");
        assert_eq!(owner, "bc");
        assert_eq!(
            message_target_assoc(&p, Some(&owner), true).as_deref(),
            Ok("bc"),
            "selected line is the target"
        );
        assert_eq!(
            message_target_assoc(&p, None, true).err(),
            Some("select the association line to place the message on"),
            "with several lines and no selection it still refuses to guess"
        );
    }

    #[test]
    fn reorder_preserves_dotted_identity() {
        // The dotted number is a requirement identity, not a display index. A
        // reorder moves rows and must leave every identity exactly as it was; the
        // old behaviour of rewriting them to 1,2,3 is the bug this test forbids.
        let mut p = RucdProject::new("test");
        p.messages = vec![
            Message {
                id: "m3".into(),
                association_id: "a1".into(),
                sequence_number: "3".into(),
                service_name: "c".into(),
                source_object_id: "A".into(),
                target_object_id: "B".into(),
                trace: Default::default(),
            },
            Message {
                id: "m1".into(),
                association_id: "a1".into(),
                sequence_number: "1.2".into(),
                service_name: "a".into(),
                source_object_id: "A".into(),
                target_object_id: "B".into(),
                trace: Default::default(),
            },
            Message {
                id: "m2".into(),
                association_id: "a1".into(),
                sequence_number: "9.4.1".into(),
                service_name: "b".into(),
                source_object_id: "A".into(),
                target_object_id: "B".into(),
                trace: Default::default(),
            },
        ];
        apply_message_order(
            &mut p,
            &["m2".to_string(), "m1".to_string(), "m3".to_string()],
        );
        let got: Vec<(String, String)> = p
            .messages
            .iter()
            .map(|m| (m.id.clone(), m.sequence_number.clone()))
            .collect();
        // New order, same numbers: position and identity are allowed to disagree.
        assert_eq!(
            got,
            vec![
                ("m2".to_string(), "9.4.1".to_string()),
                ("m1".to_string(), "1.2".to_string()),
                ("m3".to_string(), "3".to_string()),
            ]
        );
    }

    #[test]
    fn parse_sequence_accepts_depth_and_rejects_junk() {
        // Unbounded depth is a hard requirement; these spellings are the ones a user
        // will actually type, and each invalid form must fail rather than truncate.
        assert_eq!(parse_sequence("1"), Some(vec![1]));
        assert_eq!(parse_sequence("1.2.3.4.5.6"), Some(vec![1, 2, 3, 4, 5, 6]));
        assert_eq!(
            parse_sequence("  4.1  "),
            Some(vec![4, 1]),
            "outer spaces are typing noise"
        );
        for bad in [
            "",
            "1..2",
            "1.",
            ".1",
            "0",
            "1.0",
            "01",
            "1.2.0",
            "a",
            "1.a",
            "1 ,2",
            "4294967296",
        ] {
            assert_eq!(
                parse_sequence(bad),
                None,
                "{bad:?} must not parse as a requirement id"
            );
        }
    }

    #[test]
    fn sequence_ids_stay_unique_across_the_diagram() {
        // Uniqueness is diagram-wide, not per association: two lines both starting a
        // requirement at 1 is what made the old numbering ambiguous.
        let mut p = RucdProject::new("test");
        p.messages = vec![Message {
            id: "m1".into(),
            association_id: "a1".into(),
            sequence_number: "5".into(),
            service_name: "x".into(),
            source_object_id: "A".into(),
            target_object_id: "B".into(),
            trace: Default::default(),
        }];
        assert!(!sequence_is_free(&p, "5", ""), "an id in use is not free");
        assert!(
            sequence_is_free(&p, "5", "m1"),
            "a message may keep its own id"
        );
        assert!(sequence_is_free(&p, "5.1", ""), "a new id is free");
        assert!(!sequence_is_free(&p, "", ""), "empty is not an id");
        assert!(
            !sequence_is_free(&p, "01", ""),
            "a padded spelling is not an id either"
        );
        let next = next_sequence_number(&p);
        assert_eq!(
            next,
            "6".to_string(),
            "allocation continues past the highest base"
        );
        assert!(
            !next.is_empty() && parse_sequence(&next).is_some(),
            "it returns a usable id"
        );
    }

    #[test]
    fn uniqueness_ignores_spelling_not_just_whitespace() {
        // "1. 2" and "1.2" are one requirement. Comparing raw strings would call both
        // free and let two rows claim a single identity, which is the exact defect the
        // id is supposed to prevent. Uniqueness is defined on the canonical form.
        let mut p = RucdProject::new("test");
        p.messages = vec![Message {
            id: "m1".into(),
            association_id: "a1".into(),
            sequence_number: "1.2".into(),
            service_name: "x".into(),
            source_object_id: "A".into(),
            target_object_id: "B".into(),
            trace: Default::default(),
        }];
        assert_eq!(canonical_sequence("1.2"), Some("1.2".into()));
        assert_eq!(canonical_sequence("  1.2  "), Some("1.2".into()));
        assert_eq!(
            canonical_sequence("1.02"),
            None,
            "a padded component is not an id"
        );
        assert!(!sequence_is_free(&p, "1.2", ""), "exact collision");
        assert!(
            !sequence_is_free(&p, " 1.2 ", ""),
            "surrounding space is noise"
        );
        assert!(
            sequence_is_free(&p, "1.2.1", ""),
            "a deeper id is a different requirement"
        );
        assert!(sequence_is_free(&p, "13", ""), "not a re-spelling of 1.2");
    }

    /// An object with its own declared services, which is the shape the service
    /// picker reads.
    fn obj_svcs(id: &str, x: f64, y: f64, svc_names: &[&str]) -> ObjectInstantiation {
        let mut o = obj(id, x, y);
        o.services = svc_names.iter().map(|n| RustService::named(*n)).collect();
        o
    }

    /// A three-row sequence on one line, the smallest shape that shows a row moving.
    fn proj_with_messages() -> RucdProject {
        let mut p = proj_with_assocs(&["a1"]);
        p.messages = vec![
            msg("m1", "a1", "1", "query", "A", "B"),
            msg("m2", "a1", "2", "store", "A", "B"),
            msg("m3", "a1", "3", "ack", "A", "B"),
        ];
        p
    }

    #[test]
    fn delete_reports_the_row_it_took() {
        let mut p = proj_with_messages();
        let (index, removed) = delete_message_at(&mut p, "m2").expect("m2 present");
        assert_eq!(index, 1, "middle row");
        assert_eq!(removed.id, "m2");
        assert_eq!(
            p.messages.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["m1", "m3"]
        );
        assert!(
            delete_message_at(&mut p, "nope").is_none(),
            "an id that is not there is reported, not ignored"
        );
    }

    #[test]
    fn delete_restore_round_trip_is_the_identity() {
        // The property the feature depends on: delete then undo leaves the sequence
        // exactly as it was, rows included. Restoring by push would put m2 on the
        // bottom and renumber the tail, which reads like the undo worked while the
        // requirements have silently changed order.
        let before = proj_with_messages();
        let mut p = before.clone();
        let (index, removed) = delete_message_at(&mut p, "m2").unwrap();
        assert_eq!(restore_message(&mut p, removed, index), 1);
        assert_eq!(
            p.messages
                .iter()
                .map(|m| (m.id.as_str(), m.sequence_number.as_str()))
                .collect::<Vec<_>>(),
            vec![("m1", "1"), ("m2", "2"), ("m3", "3")],
            "same rows, same order"
        );
    }

    #[test]
    fn restore_clamps_a_stale_index() {
        // Delete, drop the rows below it, then undo: the recorded row no longer
        // exists. It has to land somewhere rather than panic, and the end is the only
        // position that is always available.
        let mut p = proj_with_messages();
        let (index, removed) = delete_message_at(&mut p, "m1").unwrap();
        assert_eq!(index, 0);
        p.messages.clear();
        assert_eq!(restore_message(&mut p, removed, index), 0);
        assert_eq!(p.messages.len(), 1);
        assert_eq!(p.messages[0].id, "m1");
    }

    #[test]
    fn confirm_text_names_the_requirement_being_deleted() {
        let p = proj_with_messages();
        let msg = p.messages.iter().find(|m| m.id == "m2").unwrap();
        let text = delete_confirm_text(&p, msg);
        assert!(text.contains('2'), "row number: {text}");
        assert!(text.contains("store"), "service: {text}");
        assert!(text.contains('B'), "receiver: {text}");
    }

    #[test]
    fn service_options_come_from_the_receiver() {
        // "Destination type" means the object the call lands on, which is the message
        // target. A line drawn B to A must still offer A's services, or the picker
        // offers the caller's own methods.
        let mut p = RucdProject::new("test");
        p.objects = vec![
            obj_svcs("A", 100.0, 100.0, &["a_only"]),
            obj_svcs("B", 400.0, 300.0, &["render", "query"]),
        ];
        p.associations = vec![Association {
            id: "a1".into(),
            source_id: "B".into(),
            target_id: "A".into(),
        }];
        let m = msg("m1", "a1", "1", "", "B", "A");
        assert_eq!(
            destination_service_names(&p, &m),
            vec!["a_only".to_string()],
            "the arrow points at A, so A answers"
        );
    }

    #[test]
    fn service_options_keep_order_and_drop_blanks() {
        let mut p = RucdProject::new("test");
        p.objects = vec![
            obj_svcs("A", 100.0, 100.0, &[]),
            obj_svcs("B", 400.0, 300.0, &["write", "", "read", "write"]),
        ];
        p.associations = vec![Association {
            id: "a1".into(),
            source_id: "A".into(),
            target_id: "B".into(),
        }];
        let m = msg("m1", "a1", "1", "", "A", "B");
        assert_eq!(
            destination_service_names(&p, &m),
            vec!["write".to_string(), "read".to_string()],
            "declaration order, no blanks, no repeats"
        );
    }

    #[test]
    fn service_options_fall_back_to_the_ingested_type() {
        // The instance declares none of its own, so the ingested type is the only
        // answer. A picker that read the instance alone would show nothing for most
        // objects in a real model.
        let mut p = RucdProject::new("test");
        p.ingested_types.push(RustType {
            name: "T".into(),
            is_trait: false,
            fields: vec![],
            services: vec![RustService::named("evict"), RustService::named("read")],
            enums: vec![],
            source_file: String::new(),
        });
        p.objects = vec![
            obj("A", 100.0, 100.0),
            obj_svcs("B", 400.0, 300.0, &["write"]),
        ];
        p.associations = vec![Association {
            id: "a1".into(),
            source_id: "A".into(),
            target_id: "B".into(),
        }];
        let m = msg("m1", "a1", "1", "", "A", "B");
        // Instance first, then the type, with the repeat dropped.
        assert_eq!(
            destination_service_names(&p, &m),
            vec!["write".to_string(), "evict".to_string(), "read".to_string()]
        );

        // Same target with no services of its own resolves through the type.
        p.objects[1].services.clear();
        assert_eq!(
            destination_service_names(&p, &m),
            vec!["evict".to_string(), "read".to_string()]
        );
    }

    #[test]
    fn service_options_empty_for_unknown_target() {
        let p = proj_with_messages();
        let mut m = msg("m9", "a1", "9", "", "A", "gone");
        m.target_object_id = "gone".to_string();
        assert!(destination_service_names(&p, &m).is_empty());
    }
}
