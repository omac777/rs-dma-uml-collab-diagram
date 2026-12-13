// Complete implementation with all features
// This is a large file - implementing: selection, editing, association workflow, directory dialogs, type parsing

slint::include_modules!();

use rs_dma_lib::{RucdProject, ObjectInstantiation, Association, Message, RustType, RustField, RustService, RustEnum, rust_parser::ingest_rust_sources, io::{save_project, load_project, save_project_by_name, project_path_from_name}};
use slint::{ModelRc, SharedString, VecModel};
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
    use slint::winit_030::{CustomApplicationHandler, EventResult, winit};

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
}

/// Comma-separated rendering of a field list for the Properties editor:
/// "name" or "name: ty" per entry, matching the wizard's input format.
fn fields_to_edit_string(fields: &[RustField]) -> String {
    fields
        .iter()
        .map(|f| if f.ty.is_empty() { f.name.clone() } else { format!("{}: {}", f.name, f.ty) })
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
            let ty = parts.next().map(|t| t.trim().to_string()).unwrap_or_default();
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

/// Rewrite each message's `sequence_number` to its 1-based global position in
/// `order`. Messages not named in `order` keep their existing number (this only
/// ever runs with the full id list, so it is a no-op safety branch).
fn renumber_messages(proj: &mut RucdProject, order: &[String]) {
    for (idx, id) in order.iter().enumerate() {
        if let Some(msg) = proj.messages.iter_mut().find(|m| m.id == *id) {
            msg.sequence_number = (idx + 1).to_string();
        }
    }
}

/// Restore the message vector to exactly `order` (by id) and renumber to the
/// matching 1-based global sequence. Used by undo/redo of a reorder action.
fn apply_message_order(proj: &mut RucdProject, order: &[String]) {
    proj.messages.sort_by_key(|m| {
        order.iter().position(|x| x == &m.id).unwrap_or(usize::MAX)
    });
    renumber_messages(proj, order);
}

/// Move the message `id` by `displacement` positions in the global message
/// order (across all associations). `up` moves toward the start of the list.
/// Reorders the message vector, renumbers every message to its new 1-based
/// global position, records one undoable `ReorderMessages` action (holding the
/// NEW order so undo restores the old vector order and redo reapplies this
/// one), and re-renders. Returns nothing; logs to stdout.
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
    {
        let mut proj_mut = proj.borrow_mut();
        // Reorder the message vector to match new_order, then renumber.
        proj_mut.messages.sort_by_key(|m| {
            new_order.iter().position(|x| x == &m.id).unwrap_or(usize::MAX)
        });
        renumber_messages(&mut proj_mut, &new_order);
    }
    // Record both orders so undo restores the old sequence and redo reapplies
    // the new one (see the undo/redo ReorderMessages arms).
    hist.borrow_mut().push(rs_dma_lib::history::Action::ReorderMessages { old_order, new_order });
    println!("rust-side: ✓ Moved message {}", id);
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
    let ingested_types = Rc::new(RefCell::new(Vec::<RustType>::new()));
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
    let win1 = main_window.clone_strong();
    main_window.on_new_project(move || {
        *proj1.borrow_mut() = RucdProject::new("Untitled");
        *sel1.borrow_mut() = None;
        *sel_msg1.borrow_mut() = None;
        *assoc_src1.borrow_mut() = None;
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
        win: slint::Weak<MainWindow>,
    }

    impl LoadedState {
        fn install(&self, path: &std::path::Path, loaded: RucdProject) {
            let Some(win) = self.win.upgrade() else { return; };
            *self.project.borrow_mut() = loaded;
            *self.selected_obj_id.borrow_mut() = None;
            *self.selected_msg_id.borrow_mut() = None;
            *self.assoc_source_id.borrow_mut() = None;
            self.history.borrow_mut().clear();
            // Reseed counters above every loaded id so new
            // objects/messages never collide with the file.
            let (max_obj, max_msg) = {
                let pr = self.project.borrow();
                let mo = pr.objects.iter().filter_map(|o| o.id.strip_prefix("obj").and_then(|s| s.parse::<u32>().ok())).max().unwrap_or(0);
                let mm = pr.messages.iter().filter_map(|m| m.id.strip_prefix("msg_").and_then(|s| s.parse::<u32>().ok())).max().unwrap_or(0);
                (mo, mm)
            };
            *self.next_obj_num.borrow_mut() = max_obj + 1;
            *self.next_msg_num.borrow_mut() = max_msg + 1;
            // Ingested types live in the project, so they survive save/load.
            *self.ingested_types.borrow_mut() = self.project.borrow().ingested_types.clone();
            let filename = path.file_stem().and_then(|s| s.to_str()).unwrap_or("Project");
            win.set_project_name(filename.into());
            win.set_diagram_file_name(filename.into());
            render_all(&win, &self.project.borrow(), Selection::None);
            println!("rust-side: \u{2713} Opened: {}", path.display());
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
        win: main_window.as_weak(),
    };
    let win_open = main_window.clone_strong();
    main_window.on_open_project(move || {
        let name = win_open.get_diagram_file_name().trim().to_string();
        if !name.is_empty() {
            if let Ok(path) = project_path_from_name(&name) {
                if path.exists() {
                    match load_project(&path) {
                        Ok(p) => { open_state.install(&path, p); return; }
                        Err(e) => { println!("rust-side: \u{2717} Load failed: {}", e); return; }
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
    // Writes <name>.rucd next to the executable using the toolbar name field
    // (falls back to the project name when the field is empty). No dialog.
    let proj_save = project.clone();
    let win_save = main_window.clone_strong();
    main_window.on_save_project(move || {
        let mut name = win_save.get_diagram_file_name().trim().to_string();
        if name.is_empty() {
            name = win_save.get_project_name().trim().to_string();
        }
        if name.is_empty() || name == "Untitled" {
            println!("rust-side: \u{2717} Save skipped: type a diagram name in the toolbar field first");
            return;
        }
        match save_project_by_name(&proj_save.borrow(), &name) {
            Ok(path) => {
                win_save.set_diagram_file_name(
                    path.file_stem().and_then(|s| s.to_str()).unwrap_or("diagram").into(),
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
    let win_saveas = main_window.clone_strong();
    main_window.on_save_project_as(move || {
        let initial = win_saveas.get_diagram_file_name().trim().to_string();
        let initial = if initial.is_empty() { "diagram".to_string() } else { initial };
        let dialog = rfd::FileDialog::new()
            .add_filter("RUCD", &["rucd"])
            .set_file_name(format!("{}.rucd", initial))
            .save_file();

        if let Some(path) = dialog {
            match save_project(&proj_saveas.borrow(), &path) {
                Ok(_) => {
                    win_saveas.set_diagram_file_name(
                        path.file_stem().and_then(|s| s.to_str()).unwrap_or("diagram").into(),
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
		rs_dma_lib::history::Action::DeleteDuckType { object, removed_associations, removed_messages } => {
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
		rs_dma_lib::history::Action::DeleteMessage(msg) => {
                    proj.messages.push(msg);
                    println!("rust-side: ✓ Undo: restored message");
		}
		rs_dma_lib::history::Action::MoveDuckType { id, old_x, old_y, .. } => {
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
		rs_dma_lib::history::Action::UpdateMessage { id, old_message, .. } => {
                    if let Some(msg) = proj.messages.iter_mut().find(|m| m.id == id) {
			*msg = old_message;
			println!("rust-side: ✓ Undo: restored message {}", id);
                    }
		}
			rs_dma_lib::history::Action::ReorderMessages { old_order, .. } => {
                    apply_message_order(&mut proj, &old_order);
			println!("rust-side: ✓ Undo: restored message order");
		}
            }
            drop(proj);
            *sel_undo.borrow_mut() = None;
            *sel_msg_undo.borrow_mut() = None;
            render_all(&win_undo, &proj_undo.borrow(), Selection::None);
	}
    });

    // === REDO ===
    let hist_redo = history.clone();
    let proj_redo = project.clone();
    let sel_redo = selected_obj_id.clone();
    let sel_msg_redo = selected_msg_id.clone();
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
		rs_dma_lib::history::Action::DeleteMessage(msg) => {
                    proj.messages.retain(|m| m.id != msg.id);
                    println!("rust-side: ✓ Redo: removed message {}", msg.id);
		}
		rs_dma_lib::history::Action::MoveDuckType { id, new_x, new_y, .. } => {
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
		rs_dma_lib::history::Action::UpdateMessage { id, new_message, .. } => {
                    if let Some(msg) = proj.messages.iter_mut().find(|m| m.id == id) {
			*msg = new_message;
			println!("rust-side: ✓ Redo: updated message {}", id);
                    }
		}
			rs_dma_lib::history::Action::ReorderMessages { new_order, .. } => {
                    apply_message_order(&mut proj, &new_order);
			println!("rust-side: ✓ Redo: reapplied message order");
		}
            }
            drop(proj);
            *sel_redo.borrow_mut() = None;
            *sel_msg_redo.borrow_mut() = None;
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
        let dialog = rfd::FileDialog::new()
            .pick_folder();
        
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
            let names: Vec<SharedString> = types_borrow.iter()
                .map(|t| t.name.clone().into())
                .collect();

            win4.set_ingested_type_names(ModelRc::new(VecModel::from_slice(&names)));
            println!("rust-side: Types available: {}", names.len());
        }
    });

    // === ADD OBJECT (Open 4-Step Wizard) ===
    let win_add = main_window.clone_strong();
    let types_add = ingested_types.clone();
    main_window.on_add_object(move || {
	let types_borrow = types_add.borrow();
	
	let names: Vec<SharedString> = types_borrow.iter()
	    .map(|t| t.name.clone().into())
	    .collect();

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
	println!("rust-side: → Duck-Type wizard opened ({} ingested types available)", names.len());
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
	    let fields_str = t.fields.iter()
		.map(|f| if f.ty.is_empty() { f.name.clone() } else { format!("{}: {}", f.name, f.ty) })
		.collect::<Vec<_>>()
		.join(", ");
	    let services_str = t.services.iter()
		.map(|s| s.name.clone())
		.collect::<Vec<_>>()
		.join(", ");
	    let enums_str = t.enums.iter()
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
	        let variants = parts.next()
	            .map(|v| v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect())
	            .unwrap_or_default();
	        if name.is_empty() { return None; }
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
	        borrowed.iter()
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
	render_all(&win_confirm, &proj_confirm.borrow(), sel.as_deref().map_or(Selection::None, Selection::Object));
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
                    render_all(&win6b, &proj6b.borrow(), Selection::None);
                    return;
                }
                
                let mut proj_mut = proj6b.borrow_mut();
                
                // Check if association already exists
                let exists = proj_mut.associations.iter()
                    .any(|a| (a.source_id == source && a.target_id == target) ||
                             (a.source_id == target && a.target_id == source));
                
                if exists {
                    println!("rust-side: ⚠ Association already exists between {} and {}", source, target);
                    drop(proj_mut);
                    win6b.set_creating_association(false);
                    *sel6b.borrow_mut() = None;
                    *sel_msg6b.borrow_mut() = None;
                    render_all(&win6b, &proj6b.borrow(), Selection::None);
                    return;
                }
                
                let new_assoc = Association {
                    id: format!("assoc_{}_{}", source, target),
                    source_id: source.clone(),
                    target_id: target.clone(),
                };
                proj_mut.associations.push(new_assoc.clone());
                drop(proj_mut);
                hist6b.borrow_mut().push(rs_dma_lib::history::Action::CreateAssociation(new_assoc));
                
                println!("rust-side: ✓ Created association: {} → {}", source, target);
                win6b.set_creating_association(false);
                *assoc_src2.borrow_mut() = None;
                *sel6b.borrow_mut() = None;
                *sel_msg6b.borrow_mut() = None;
                
                render_all(&win6b, &proj6b.borrow(), Selection::None);
            } else {
                // First object clicked
                *assoc_src2.borrow_mut() = Some(id.clone());
                *sel6b.borrow_mut() = Some(id.clone());
                // Object selection is mutually exclusive with message
                // selection: drop any pending message editor.
                *sel_msg6b.borrow_mut() = None;
                println!("rust-side: → Selected first object: {}", id);
                
                // Highlight the selected object
                render_all(&win6b, &proj6b.borrow(), Selection::Object(&id));
            }
        } else {
            // Normal selection mode
            *sel6b.borrow_mut() = Some(id.clone());
            // Object selection is mutually exclusive with message
            // selection: drop any pending message editor.
            *sel_msg6b.borrow_mut() = None;
            println!("rust-side: ✓ Selected object: {}", id);
            render_all(&win6b, &proj6b.borrow(), Selection::Object(&id));
        }
    });

    // === MESSAGE SELECTION (Properties pane message editor) ===
    let msg_sel_proj = project.clone();
    let msg_sel_win = main_window.clone_strong();
    let sel_msg_sel = selected_msg_id.clone();
    let sel_obj_sel = selected_obj_id.clone();
    main_window.on_message_clicked(move |msg_id: slint::SharedString| {
        let id = msg_id.to_string();
        // Message selection is mutually exclusive with object selection.
        *sel_obj_sel.borrow_mut() = None;
        *sel_msg_sel.borrow_mut() = Some(id.clone());
        // Clicking a message also exits any in-progress creation modes so
        // the next canvas click is a plain selection.
        msg_sel_win.set_creating_association(false);
        msg_sel_win.set_creating_message(false);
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
            old_message: updated.0,
            new_message: updated.1,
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
        move_message_by_displacement(&down_win, &down_proj, &down_hist, &down_sel, displacement, false);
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
        obj_edit_hist.borrow_mut().push(rs_dma_lib::history::Action::UpdateDuckType {
            id: id.clone(),
            old_object,
            new_object,
        });
        println!("rust-side: ✓ Updated duck-type {}", id);
        render_all(&obj_edit_win, &obj_edit_proj.borrow(), Selection::Object(&id));
    });

    // === MESSAGE CREATION (Phase 4b) ===
    let msg_proj = project.clone();
    let msg_window = main_window.clone_strong();
    let msg_ingested = ingested_types.clone();
    let msg_hist = history.clone();
    let msg_next = next_msg_num.clone();
    
    main_window.on_add_message(move || {
        msg_window.set_creating_message(true);
        
        // Clone data we need before mutable borrow
        let (assoc_id, target_id, source_id) = {
            let proj_borrow = msg_proj.borrow();
            if proj_borrow.associations.is_empty() {
                println!("rust-side: ⚠ No associations");
                drop(proj_borrow);
                msg_window.set_creating_message(false);
                return;
            }
            let assoc = &proj_borrow.associations[0];
            (assoc.id.clone(), assoc.target_id.clone(), assoc.source_id.clone())
        };
        
        // Get service name
        let service_name = {
            let proj_borrow = msg_proj.borrow();
            if let Some(obj) = proj_borrow.objects.iter().find(|o| o.id == target_id) {
                let types = msg_ingested.borrow();
                types.iter().find(|t| t.name == obj.type_name)
                    .and_then(|t| t.services.first().map(|s| s.name.clone()))
                    .unwrap_or_else(|| "process_request".to_string())
            } else {
                "service_call".to_string()
            }
        };
        
        // Create message
        {
            let mut proj_mut = msg_proj.borrow_mut();
            let msg_count = proj_mut.messages.iter()
                .filter(|m| m.association_id == assoc_id).count();
            let seq_num = format!("{}.1", msg_count + 1);
            let msg_id = {
                let n = *msg_next.borrow_mut();
                *msg_next.borrow_mut() = n + 1;
                format!("msg_{}", n)
            };
            
            let new_msg = Message {
                id: msg_id,
                association_id: assoc_id,
                sequence_number: seq_num.clone(),
                service_name: service_name.clone(),
                source_object_id: source_id,
                target_object_id: target_id,
            };
            proj_mut.messages.push(new_msg.clone());
            drop(proj_mut);
            msg_hist.borrow_mut().push(rs_dma_lib::history::Action::CreateMessage(new_msg));
            
            println!("rust-side: ✓ Message created: {} → {}", seq_num, service_name);
        }
        
        msg_window.set_creating_message(false);
        render_all(&msg_window, &msg_proj.borrow(), Selection::None);
    });

    // Association line clicked (when in message mode)  
    let msg_proj2 = project.clone();
    let msg_window2 = main_window.clone_strong();
    let msg_ingested2 = ingested_types.clone();
    let msg_hist2 = history.clone();
    let msg_next2 = next_msg_num.clone();
    
    main_window.on_association_line_clicked(move |clicked_id: slint::SharedString| {
        let is_msg_mode = msg_window2.get_creating_message();
        
        if !is_msg_mode { return; }
        
        // Use the association the user actually clicked.
        let want_id = clicked_id.to_string();
        let (assoc_id, target_id, source_id) = {
            let proj_borrow = msg_proj2.borrow();
            if proj_borrow.associations.is_empty() {
                println!("rust-side: ⚠ No associations");
                return;
            }
            let assoc = proj_borrow.associations.iter()
                .find(|a| a.id == want_id)
                .or_else(|| proj_borrow.associations.first())
                .expect("checked empty above");
            (assoc.id.clone(), assoc.target_id.clone(), assoc.source_id.clone())
        };
        
        println!("rust-side: → Association clicked for message: {}", assoc_id);
        
        // Get service name
        let service_name = {
            let proj_borrow = msg_proj2.borrow();
            if let Some(obj) = proj_borrow.objects.iter().find(|o| o.id == target_id) {
                let types = msg_ingested2.borrow();
                types.iter().find(|t| t.name == obj.type_name)
                    .and_then(|t| t.services.first().map(|s| s.name.clone()))
                    .unwrap_or_else(|| "process_request".to_string())
            } else {
                "service_call".to_string()
            }
        };
        
        // Create message
        {
            let mut proj_mut = msg_proj2.borrow_mut();
            let msg_count = proj_mut.messages.iter()
                .filter(|m| m.association_id == assoc_id).count();
            let seq_num = format!("{}.1", msg_count + 1);
            let msg_id = {
                let n = *msg_next2.borrow_mut();
                *msg_next2.borrow_mut() = n + 1;
                format!("msg_{}", n)
            };
            
            let new_msg = Message {
                id: msg_id,
                association_id: assoc_id,
                sequence_number: seq_num.clone(),
                service_name: service_name.clone(),
                source_object_id: source_id,
                target_object_id: target_id,
            };
            proj_mut.messages.push(new_msg.clone());
            drop(proj_mut);
            msg_hist2.borrow_mut().push(rs_dma_lib::history::Action::CreateMessage(new_msg));
            
            println!("rust-side: ✓ Message created: {} → {}", seq_num, service_name);
        }
        
        msg_window2.set_creating_message(false);
        render_all(&msg_window2, &msg_proj2.borrow(), Selection::None);
    });

    // === SHOW SAMPLE OBJECTS ===
    let win7 = main_window.clone_strong();
    let proj7 = project.clone();
    let sel7b = selected_obj_id.clone();
    let sel_msg7b = selected_msg_id.clone();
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
        pb.objects.push(ObjectInstantiation {
            id: "A".into(),
            name: "A: App".into(),
            type_name: "App".into(),
	    instantiation_name: "A".into(),
	    fields: vec![],
	    services: vec![],
	    enums: vec![],
            is_trait: false,
            x: 300.0,
            y: 100.0,
            width: 150.0,
            height: 80.0,
        });
        pb.objects.push(ObjectInstantiation {
            id: "B".into(),
            name: "B: Database".into(),
            type_name: "Database".into(),
	    instantiation_name: "B".into(),
	    fields: vec![],
	    services: vec![],
	    enums: vec![],
            is_trait: false,
            x: 100.0,
            y: 400.0,
            width: 150.0,
            height: 80.0,
        });
        pb.objects.push(ObjectInstantiation {
            id: "C".into(),
            name: "C: Cache".into(),
            type_name: "Cache".into(),
	    instantiation_name: "C".into(),
	    fields: vec![],
	    services: vec![],
	    enums: vec![],
            is_trait: false,
            x: 500.0,
            y: 400.0,
            width: 150.0,
            height: 80.0,
        });
        
        // Create 3 associations: (A,B), (B,C), (C,A)
        pb.associations.push(Association { id: "AB".into(), source_id: "A".into(), target_id: "B".into() });
        pb.associations.push(Association { id: "BC".into(), source_id: "B".into(), target_id: "C".into() });
        pb.associations.push(Association { id: "CA".into(), source_id: "C".into(), target_id: "A".into() });
        
        // Create 9 messages: 3 per association
        pb.messages.push(Message { id: "msg1".into(), association_id: "AB".into(), sequence_number: "1.1".into(), service_name: "message1".into(), source_object_id: "A".into(), target_object_id: "B".into() });
        pb.messages.push(Message { id: "msg2".into(), association_id: "AB".into(), sequence_number: "2.1".into(), service_name: "message2".into(), source_object_id: "A".into(), target_object_id: "B".into() });
        pb.messages.push(Message { id: "msg3".into(), association_id: "AB".into(), sequence_number: "3.1".into(), service_name: "message3".into(), source_object_id: "A".into(), target_object_id: "B".into() });
        
        pb.messages.push(Message { id: "msg4".into(), association_id: "BC".into(), sequence_number: "1.2".into(), service_name: "message4".into(), source_object_id: "B".into(), target_object_id: "C".into() });
        pb.messages.push(Message { id: "msg5".into(), association_id: "BC".into(), sequence_number: "2.2".into(), service_name: "message5".into(), source_object_id: "B".into(), target_object_id: "C".into() });
        pb.messages.push(Message { id: "msg6".into(), association_id: "BC".into(), sequence_number: "3.2".into(), service_name: "message6".into(), source_object_id: "B".into(), target_object_id: "C".into() });
        
        pb.messages.push(Message { id: "msg7".into(), association_id: "CA".into(), sequence_number: "1.3".into(), service_name: "message7".into(), source_object_id: "C".into(), target_object_id: "A".into() });
        pb.messages.push(Message { id: "msg8".into(), association_id: "CA".into(), sequence_number: "2.3".into(), service_name: "message8".into(), source_object_id: "C".into(), target_object_id: "A".into() });
        pb.messages.push(Message { id: "msg9".into(), association_id: "CA".into(), sequence_number: "3.3".into(), service_name: "message9".into(), source_object_id: "C".into(), target_object_id: "A".into() });
        
        drop(pb);
        *sel7b.borrow_mut() = None;
        *sel_msg7b.borrow_mut() = None;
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
        render_all(&win8, &project.borrow(), sel.as_deref().map_or(Selection::None, Selection::Object));
    });

    println!("rust-side: Ready! Features:");
    println!("rust-side:   • Ingest Rust: Scan directory for types");
    println!("rust-side:   • +Object: Add objects with type selection dialog");
    println!("rust-side:   • Association: Click mode, then select source→destination");
    println!("rust-side:   • Message: Click mode, then select association (TODO)");
    println!("rust-side:   • Sample Objects: Demo triangle with 9 messages");
    
    main_window.run().expect("Event loop error");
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
    let objects: Vec<CanvasObject> = proj.objects.iter().map(|obj| {
        let attrs_text = obj.fields.iter()
            .map(|f| if f.ty.is_empty() { f.name.clone() } else { format!("{}: {}", f.name, f.ty) })
            .collect::<Vec<_>>()
            .join("\n");
        let svc_text = obj.services.iter()
            .map(|s| s.name.clone())
            .collect::<Vec<_>>()
            .join("\n");
        let enum_text = obj.enums.iter()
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
    }).collect();
    window.set_canvas_objects(ModelRc::new(VecModel::from_slice(&objects)));

    // --- Associations (drawn BEFORE objects so they appear behind) ---
    // Original "Sample Objects" spirit (see David's reference screenshot):
    // each association's messages form one stack perpendicular to the line,
    // centered on the association midpoint, 18px pitch (label height), earliest
    // first. A cyan angle chip sits one pitch beyond the stack, on the same
    // side as the earliest message.
    let msg_spacing = 18.0_f64;
    let assocs: Vec<CanvasAssoc> = proj.associations.iter()
        .filter_map(|assoc| {
            let (src, tgt) = find_association_endpoints(proj, assoc)?;
            let dx = tgt.0 - src.0;
            let dy = tgt.1 - src.1;
            let length = ((dx * dx) + (dy * dy)).sqrt();
            let angle = dy.atan2(dx);
            let mid_x = (src.0 + tgt.0) / 2.0;
            let mid_y = (src.1 + tgt.1) / 2.0;

            // Yellow chip placement (original formula): one pitch beyond the
            // message stack, on the side of the first (earliest) message.
            let n = proj.messages.iter().filter(|m| m.association_id == assoc.id).count() as f64;
            let (chip_x, chip_y) = if length > 0.0 {
                let perp_x = -dy / length;
                let perp_y = dx / length;
                let half_extent = ((n - 1.0) / 2.0) * msg_spacing;
                let chip_offset_mag = half_extent + msg_spacing;
                (mid_x - perp_x * chip_offset_mag, mid_y - perp_y * chip_offset_mag)
            } else {
                (mid_x, mid_y)
            };

            Some(CanvasAssoc {
                id: assoc.id.clone().into(),
                x: mid_x as f32,
                y: mid_y as f32,
                len: length as f32,
                angle: angle.to_degrees() as f32,
                sel_state: 0,
                angle_chip_x: chip_x as f32,
                angle_chip_y: chip_y as f32,
            })
        }).collect();
    window.set_canvas_assocs(ModelRc::new(VecModel::from_slice(&assocs)));

    // --- Messages: perpendicular stack on each association line ---
    // Each message sits at mid + perp * (index - (count-1)/2) * spacing,
    // where perp is the unit normal of the association. The earliest message
    // of an association is first along the stack. Each label rotates along
    // its true message direction (flipped when the message runs against its
    // association), exactly as the original Sample Objects render.
    let msgs: Vec<CanvasMsg> = proj.messages.iter()
        .filter_map(|msg| {
            let assoc = proj.associations.iter().find(|a| a.id == msg.association_id)?;
            let (src, tgt) = find_association_endpoints(proj, assoc)?;
            let dx = tgt.0 - src.0;
            let dy = tgt.1 - src.1;
            let length = ((dx * dx) + (dy * dy)).sqrt();
            if length == 0.0 {
                return None;
            }

            let is_reversed = msg.source_object_id == assoc.target_id;
            // True (un-normalized) message direction, used only to decide the
            // arrow glyph; the label itself is rotated by the upright-normalized
            // angle below.
            let true_dir_angle = if is_reversed {
                dy.atan2(dx) + std::f64::consts::PI
            } else {
                dy.atan2(dx)
            };
            // Label rotation must keep the chip-stack text upright: fold the
            // direction angle into (-90°, 90°]. A raw base_angle + 180° for
            // reversed messages (or any base_angle beyond ±90°) would render
            // the text upside-down. Two-step fold avoids the infinite loop a
            // naive while-loop hits exactly at ±180°.
            let mut dir_angle = true_dir_angle.rem_euclid(2.0 * std::f64::consts::PI);
            if dir_angle > std::f64::consts::PI {
                dir_angle -= 2.0 * std::f64::consts::PI;
            }
            if dir_angle > std::f64::consts::FRAC_PI_2 {
                dir_angle -= std::f64::consts::PI;
            } else if dir_angle <= -std::f64::consts::FRAC_PI_2 {
                dir_angle += std::f64::consts::PI;
            }
            // The glyph points along the label's +x axis when that axis aligns
            // with the true message direction. `true_dir_angle - dir_angle` is
            // always an exact multiple of π (the fold only adds/subtracts π),
            // so its cosine is ±1 with no angle-wrapping ambiguity: +1 means
            // the +x glyph points along the message (right arrow), -1 means it
            // points against it (left arrow).
            let arrow_points_left = (true_dir_angle - dir_angle).cos() < 0.0;

            // Index within this association's messages, in project order.
            let msgs_on_assoc: Vec<&Message> = proj.messages.iter()
                .filter(|m| m.association_id == msg.association_id)
                .collect();
            let msg_count = msgs_on_assoc.len() as f64;
            let msg_index = msgs_on_assoc.iter().position(|m| m.id == msg.id).unwrap_or(0) as f64;

            let mid_x = (src.0 + tgt.0) / 2.0;
            let mid_y = (src.1 + tgt.1) / 2.0;
            let center_offset = (msg_index - (msg_count - 1.0) / 2.0) * msg_spacing;
            let perp_x = -dy / length;
            let perp_y = dx / length;
            let msg_x = mid_x + perp_x * center_offset;
            let msg_y = mid_y + perp_y * center_offset;

            Some(CanvasMsg {
                id: msg.id.clone().into(),
                seq: msg.sequence_number.clone().into(),
                svc: msg.service_name.clone().into(),
                x: msg_x as f32,
                y: msg_y as f32,
                angle: dir_angle.to_degrees() as f32,
                // Arrow direction: the normalized label rotation keeps text
                // upright, so the glyph must encode the *true* message
                // direction separately. After normalization the chip's +x axis
                // points along `dir_angle`; the message runs along the original
                // (un-normalized) direction, so flip the glyph whenever the
                // normalization subtracted 180° (i.e. the two differ by π).
                reversed: arrow_points_left,
            })
        }).collect();
    window.set_canvas_msgs(ModelRc::new(VecModel::from_slice(&msgs)));

    println!("rust-side: ✓ Rendered {} objects, {} associations, {} messages (no slot caps)",
        objects.len(), assocs.len(), msgs.len());

    // Update properties panel: exactly one editor is populated at a time.
    // slint-ui shows the message editor iff selected_msg_id != "" and the
    // object editor iff selected_obj_id != "" && selected_msg_id == "".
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
                window.set_msg_edit_reversed(reversed);
                // Current 1-based global position in the whole message list.
                let pos = proj.messages.iter().position(|m| m.id == msg.id).unwrap_or(0);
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
    }
}

fn find_association_endpoints(proj: &RucdProject, assoc: &Association) -> Option<((f64, f64), (f64, f64))> {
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
        proj.objects.iter().map(|o| (o.id.clone(), o.x, o.y)).collect()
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
        proj.objects.iter().map(|o| (o.id.clone(), o.x, o.y)).collect()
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

    println!("rust-side: ✓ Layout: {} objects, equal-gravity n-body simulation", count);
}
