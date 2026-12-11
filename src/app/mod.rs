pub mod state;

use crate::app::state::{EditField, EditState, SelectorState, SelectorType};
use crate::domain::kanban::{Column, KanbanData, Project, Tag, fingerprint_bytes};
use anyhow::Result;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

static EDITOR_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Builds the external editor command. `$EDITOR` may contain arguments
/// (e.g. "code --wait" or "emacs -nw") and shell-style quoted paths,
/// so it is split into program + args instead of being used verbatim.
fn build_editor_command(editor: &str, file: &Path) -> Option<std::process::Command> {
    let mut parts = shell_words::split(editor).ok()?.into_iter();
    let program = parts.next()?;
    let mut cmd = std::process::Command::new(program);
    cmd.args(parts).arg(file);
    Some(cmd)
}

fn editor_exited_successfully(editor: &str, file: &std::path::Path) -> bool {
    build_editor_command(editor, file)
        .and_then(|mut command| command.status().ok())
        .is_some_and(|status| status.success())
}

/// Creates the temporary markdown file handed to the external editor.
///
/// The file is created with `O_EXCL` semantics and retried under a fresh
/// name on collision: a predictable name inside the world-writable temp
/// dir must never follow a pre-existing symlink. On Unix it is then
/// restricted to owner-only (`0600`) since card contents may be sensitive.
///
/// Returns the path and the open handle (still at offset 0).
fn create_secure_temp_file(initial_content: &str) -> Option<(PathBuf, std::fs::File)> {
    create_secure_temp_file_in(&std::env::temp_dir(), initial_content, || {
        EDITOR_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    })
}

fn create_secure_temp_file_in(
    temp_dir: &Path,
    initial_content: &str,
    mut next_unique: impl FnMut() -> u64,
) -> Option<(PathBuf, std::fs::File)> {
    use std::io::Write;
    for _ in 0..16 {
        let temp_file = temp_dir.join(format!(
            "kanbanban_edit_{}_{}.md",
            std::process::id(),
            next_unique()
        ));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        if let Ok(mut file) = options.open(&temp_file) {
            if file.write_all(initial_content.as_bytes()).is_ok() {
                return Some((temp_file, file));
            }
            drop(file);
            let _ = std::fs::remove_file(&temp_file);
        }
    }
    None
}

/// Defines the possible interaction states of the application.
/// Used by the event handler to determine how to interpret key presses
/// and by the UI to determine which modals to render.
#[derive(PartialEq, Clone, Copy, Debug)]
pub enum InputMode {
    /// Main board navigation
    Normal,
    /// Editing a specific card's fields
    Editing,
    /// Modal for picking tags/categories
    Selector,
    /// Information overlay
    Help,
    /// Confirming if unsaved changes should be kept
    ExitingModal,
    /// Confirming card deletion
    DeleteConfirmation,
    /// Input for board name
    ProjectRename,
    /// Input for column name
    ColumnRename,
    /// Input for new column title
    ColumnNew,
    /// Confirming column (and its cards) deletion
    ColumnDelete,
    /// Scrollable full-text view of a card
    ViewCard,
    /// Search/Filter mode
    Filter,
    /// Confirming quit while the disk copy is unsaved
    QuitConfirmation,
    /// The file changed outside the app
    SaveConflict,
}

/// The central state controller of the application.
///
/// This struct holds the Kanban data, UI state, navigation indices,
/// and sub-states for modals (editing, tag selection, etc.).
pub struct App {
    /// The actual Kanban data (projects, columns, cards, tags)
    pub data: KanbanData,
    /// Path to the persistence file (usually kbb.yaml)
    pub filepath: PathBuf,
    /// Flag to signal the main loop to terminate
    pub should_quit: bool,

    // --- UI State ---
    /// Current interaction mode
    pub mode: InputMode,
    /// Tracks previous mode for returning from temporary modals (like Help or Confirm)
    pub previous_mode: Option<InputMode>,
    /// Temporary text shown in the footer
    pub status_message: Option<String>,
    /// When the status message was set (used for auto-hiding)
    pub status_time: Option<Instant>,
    /// Vertical scroll offset for the Detail View
    pub view_scroll_y: u16,
    /// Flag to force a full terminal clear (e.g., after returning from Vim)
    pub should_redraw: bool,
    /// True when memory contains changes not written to disk
    pub dirty_file: bool,
    /// True when the status message is an error that must stay visible
    pub status_is_error: bool,
    /// Persistence error that must survive later transient status messages
    pub save_error: Option<String>,
    /// Hash of the file contents after load or the last successful save
    pub file_fingerprint: Option<u64>,

    // --- Navigation State (Pointer Indices) ---
    /// We use indices instead of references to the data because Rust's
    /// borrow checker would prevent us from holding a reference to a
    /// Card while also needing a mutable reference to the App to handle events.
    pub current_project_idx: usize,
    pub current_col_idx: usize,
    pub current_card_idx: usize,

    // --- Sub-States (Contextual Data) ---
    /// State container for the card editor
    pub edit_state: Option<EditState>,
    /// State container for the tag/category picker
    pub selector_state: Option<SelectorState>,

    // --- Temporary Input Buffers ---
    /// Buffer for renaming projects/columns
    pub prompt_input: String,
    /// Buffer for the global search filter
    pub filter_query: String,
}

impl App {
    /// Initializes a new App instance by loading data from the provided path.
    /// If the file doesn't exist, it initializes with default Kanban board structure.
    pub fn new(filepath: PathBuf) -> Result<Self> {
        let (data, file_fingerprint) = KanbanData::load_with_fingerprint(&filepath)?;
        Ok(Self {
            data,
            filepath,
            should_quit: false,
            mode: InputMode::Normal,
            previous_mode: None,
            current_project_idx: 0,
            current_col_idx: 0,
            current_card_idx: 0,
            edit_state: None,
            selector_state: None,
            status_message: None,
            status_time: None,
            prompt_input: String::new(),
            filter_query: String::new(),
            view_scroll_y: 0,
            should_redraw: false,
            dirty_file: false,
            status_is_error: false,
            save_error: None,
            file_fingerprint,
        })
    }

    // --- Data Access Helpers ---

    /// Returns a reference to the project currently being viewed.
    ///
    /// # Panics
    /// Panics if `data.projects` is empty. This invariant is upheld by
    /// `KanbanData::load` and `KanbanData::default`, which both guarantee
    /// at least one project exists.
    pub fn current_project(&self) -> &Project {
        &self.data.projects[self.current_project_idx]
    }

    /// Returns a mutable reference to the project currently being viewed.
    /// See [`Self::current_project`] for the non-empty invariant.
    pub fn current_project_mut(&mut self) -> &mut Project {
        &mut self.data.projects[self.current_project_idx]
    }

    fn fingerprint_path(path: &PathBuf) -> Option<u64> {
        std::fs::read(path).ok().map(|b| fingerprint_bytes(&b))
    }

    fn disk_changed(&self) -> bool {
        Self::fingerprint_path(&self.filepath) != self.file_fingerprint
    }

    fn set_status(&mut self, message: String, is_error: bool) {
        self.status_message = Some(message);
        self.status_time = Some(Instant::now());
        self.status_is_error = is_error;
    }

    /// Serializes current state to the YAML file and updates the UI status message.
    /// Returns true only when the disk copy is up to date.
    pub fn save_with_feedback(&mut self) -> bool {
        self.save_with_feedback_inner(false)
    }

    fn save_with_feedback_forced(&mut self) -> bool {
        self.save_with_feedback_inner(true)
    }

    fn save_with_feedback_inner(&mut self, overwrite_external: bool) -> bool {
        self.dirty_file = true;
        if !overwrite_external && self.disk_changed() {
            let message = "Error saving: board file changed outside kbb".to_string();
            self.save_error = Some(message.clone());
            self.set_status(message, true);
            self.mode = InputMode::SaveConflict;
            return false;
        }

        match self.data.save_with_fingerprint(&self.filepath) {
            Ok(fingerprint) => {
                self.file_fingerprint = Some(fingerprint);
                self.dirty_file = false;
                self.save_error = None;
                self.set_status("Saved successfully".to_string(), false);
                true
            }
            Err(e) => {
                let message = format!("Error saving: {}", e);
                self.save_error = Some(message.clone());
                self.set_status(message, true);
                false
            }
        }
    }

    pub fn overwrite_external_changes(&mut self) {
        if self.save_with_feedback_forced() {
            self.mode = InputMode::Normal;
        }
    }

    pub fn reload_from_disk(&mut self) {
        match KanbanData::load_with_fingerprint(&self.filepath) {
            Ok((data, fingerprint)) => {
                self.data = data;
                self.file_fingerprint = fingerprint;
                self.dirty_file = false;
                self.save_error = None;
                self.current_col_idx = 0;
                self.current_card_idx = 0;
                self.snap_selection_to_visible();
                self.edit_state = None;
                self.selector_state = None;
                self.mode = InputMode::Normal;
                self.set_status("Reloaded from disk".to_string(), false);
            }
            Err(e) => self.set_status(format!("Error reloading: {}", e), true),
        }
    }

    pub fn retry_save_and_quit(&mut self) {
        if self.save_with_feedback() {
            self.should_quit = true;
        }
    }

    /// Returns true when the currently selected card exists and is visible
    /// (i.e. not hidden by the active filter). Card-scoped actions must not
    /// operate on an invisible selection — that would let users delete or move
    /// a card they cannot see.
    fn selected_card_visible(&self) -> bool {
        self.current_project()
            .columns
            .get(self.current_col_idx)
            .and_then(|c| c.cards.get(self.current_card_idx))
            .is_some_and(|card| self.card_matches_filter(card))
    }

    /// If the selected card is filtered out, moves the selection to the first
    /// matching (visible) card in the column. No-op when nothing matches.
    fn snap_selection_to_visible(&mut self) {
        let Some(col) = self.current_project().columns.get(self.current_col_idx) else {
            return;
        };
        if col
            .cards
            .get(self.current_card_idx)
            .is_some_and(|c| self.card_matches_filter(c))
        {
            return;
        }
        if let Some(idx) = col.cards.iter().position(|c| self.card_matches_filter(c)) {
            self.current_card_idx = idx;
        }
    }

    /// Signals the application to close.
    pub fn quit(&mut self) {
        self.should_quit = true;
    }

    /// Toggles the help overlay.
    pub fn toggle_help(&mut self) {
        match self.mode {
            InputMode::Normal => self.mode = InputMode::Help,
            InputMode::Help => self.mode = InputMode::Normal,
            _ => {}
        }
    }

    // --- Filter / Search Logic ---

    pub fn start_filter(&mut self) {
        self.mode = InputMode::Filter;
    }

    pub fn stop_filter(&mut self) {
        self.mode = InputMode::Normal;
        // The filter stays applied: keep the selection on a visible card.
        self.snap_selection_to_visible();
    }

    pub fn clear_filter(&mut self) {
        self.filter_query.clear();
        self.mode = InputMode::Normal;
    }

    pub fn filter_input_char(&mut self, c: char) {
        self.filter_query.push(c);
    }

    pub fn filter_input_backspace(&mut self) {
        self.filter_query.pop();
    }

    /// Logic for the global filter. Checks title, category, and tags.
    pub fn card_matches_filter(&self, card: &crate::domain::kanban::Card) -> bool {
        if self.filter_query.is_empty() {
            return true;
        }
        card.matches_query(&self.filter_query.to_lowercase())
    }

    // --- Navigation (Column/Card) ---

    pub fn next_column(&mut self) {
        let len = self.current_project().columns.len();
        if len > 0 {
            self.current_col_idx = (self.current_col_idx + 1) % len;
            self.clamp_card_selection();
            self.snap_selection_to_visible();
        }
    }

    pub fn prev_column(&mut self) {
        let len = self.current_project().columns.len();
        if len > 0 {
            if self.current_col_idx == 0 {
                self.current_col_idx = len - 1;
            } else {
                self.current_col_idx -= 1;
            }
            self.clamp_card_selection();
            self.snap_selection_to_visible();
        }
    }

    /// Moves the selection to the next card that matches the active filter
    /// (filtered-out cards are skipped so they can never be selected).
    pub fn next_card(&mut self) {
        let Some(col) = self.current_project().columns.get(self.current_col_idx) else {
            return;
        };
        let mut idx = self.current_card_idx + 1;
        while idx < col.cards.len() && !self.card_matches_filter(&col.cards[idx]) {
            idx += 1;
        }
        if idx < col.cards.len() {
            self.current_card_idx = idx;
        }
    }

    /// Moves the selection to the previous card that matches the active filter.
    pub fn prev_card(&mut self) {
        let Some(col) = self.current_project().columns.get(self.current_col_idx) else {
            return;
        };
        let mut idx = self.current_card_idx.min(col.cards.len());
        while idx > 0 {
            idx -= 1;
            if self.card_matches_filter(&col.cards[idx]) {
                self.current_card_idx = idx;
                return;
            }
        }
    }

    /// Ensures card selection doesn't result in an "index out of bounds" error.
    /// MUST be called whenever columns are swapped, cards are moved, or
    /// the filter query is updated.
    fn clamp_card_selection(&mut self) {
        let Some(col) = self.current_project().columns.get(self.current_col_idx) else {
            self.current_card_idx = 0;
            return;
        };
        if col.cards.is_empty() {
            self.current_card_idx = 0;
        } else if self.current_card_idx >= col.cards.len() {
            self.current_card_idx = col.cards.len() - 1;
        }
    }

    // --- Detail View ---

    pub fn open_detail_view(&mut self) {
        // Only open when the selection points at a real, visible card
        // (guards against empty columns and filtered-out selections).
        if self.selected_card_visible() {
            self.view_scroll_y = 0;
            self.mode = InputMode::ViewCard;
        }
    }

    pub fn close_detail_view(&mut self) {
        self.mode = InputMode::Normal;
    }

    pub fn view_scroll_down(&mut self) {
        self.view_scroll_y = self.view_scroll_y.saturating_add(1);
    }

    pub fn view_scroll_up(&mut self) {
        if self.view_scroll_y > 0 {
            self.view_scroll_y -= 1;
        }
    }

    // --- External Editor Handling ---

    /// Spawns an external editor (Vim/Nano) to edit the card's long-form description.
    /// This method suspends the TUI, runs the editor process, and resumes the TUI.
    pub fn open_external_editor(&mut self) {
        #[cfg(not(test))]
        {
            use crossterm::{
                cursor, execute,
                terminal::{EnterAlternateScreen, LeaveAlternateScreen},
            };

            let editor = std::env::var("EDITOR").unwrap_or_else(|_| "vim".to_string());
            self.open_external_editor_with_runner(&editor, |file| {
                let _ = crossterm::terminal::disable_raw_mode();
                let _ = execute!(std::io::stdout(), LeaveAlternateScreen, cursor::Show);
                let success = editor_exited_successfully(&editor, file);
                let _ = execute!(std::io::stdout(), EnterAlternateScreen, cursor::Hide);
                let _ = crossterm::terminal::enable_raw_mode();
                success
            });
        }

        #[cfg(test)]
        {
            self.open_external_editor_with_runner("test-editor", |file| {
                use std::fs::OpenOptions;
                use std::io::Write;
                if let Ok(mut output) = OpenOptions::new().append(true).open(file) {
                    let _ = writeln!(output, "\n[Edited Externally]");
                    let _ = output.sync_all();
                }
                true
            });
        }
    }

    fn open_external_editor_with_runner(
        &mut self,
        editor: &str,
        run_editor: impl FnOnce(&Path) -> bool,
    ) {
        // Validation: Editor is only available in Editing mode (focused on Description) or View mode.
        if self.mode == InputMode::Editing {
            if let Some(state) = &self.edit_state
                && state.focused_field != EditField::Description
            {
                self.set_status("Focus Description to open editor".to_string(), false);
                return;
            }
        } else if self.mode != InputMode::ViewCard {
            return;
        }

        let initial_content = if self.mode == InputMode::Editing {
            self.edit_state
                .as_ref()
                .map(|s| s.description.clone())
                .unwrap_or_default()
        } else {
            let Some(col) = self.current_project().columns.get(self.current_col_idx) else {
                return;
            };
            let Some(card) = col.cards.get(self.current_card_idx) else {
                return;
            };
            card.description.clone()
        };

        let Some((temp_file, file)) = create_secure_temp_file(&initial_content) else {
            self.set_status("Failed to create temp file".into(), false);
            return;
        };
        drop(file);

        let success = run_editor(&temp_file);
        self.should_redraw = true;
        if !success {
            self.set_status(format!("Editor failed or was aborted: {editor}"), false);
            let _ = std::fs::remove_file(&temp_file);
            return;
        }

        // Read updated content back into the app state
        match std::fs::read_to_string(&temp_file) {
            Ok(content) => {
                if self.mode == InputMode::Editing {
                    if let Some(state) = &mut self.edit_state {
                        state.description = content;
                        state.cursor_position = state.description.len();
                    }
                } else {
                    let idx = self.current_card_idx;
                    let col_idx = self.current_col_idx;
                    if let Some(col) = self.current_project_mut().columns.get_mut(col_idx)
                        && let Some(card) = col.cards.get_mut(idx)
                    {
                        card.description = content;
                        self.save_with_feedback();
                    }
                }
            }
            Err(_) => self.set_status("Failed to read editor output".into(), false),
        }
        let _ = std::fs::remove_file(temp_file);
    }

    // --- Column Operations ---

    pub fn start_new_column(&mut self) {
        self.prompt_input = String::new();
        self.mode = InputMode::ColumnNew;
    }

    pub fn confirm_new_column(&mut self) {
        let title = self.prompt_input.trim().to_string();
        if !title.is_empty() {
            let new_col = Column {
                title,
                cards: Vec::new(),
                scroll_offset: 0,
            };
            self.current_project_mut().columns.push(new_col);
            self.current_col_idx = self.current_project().columns.len() - 1;
            self.current_card_idx = 0;
            self.save_with_feedback();
        }
        if self.mode != InputMode::SaveConflict {
            self.mode = InputMode::Normal;
        }
    }

    pub fn start_rename_column(&mut self) {
        let Some(col) = self.current_project().columns.get(self.current_col_idx) else {
            return;
        };
        self.prompt_input = col.title.clone();
        self.mode = InputMode::ColumnRename;
    }

    pub fn confirm_rename_column(&mut self) {
        let title = self.prompt_input.trim().to_string();
        if !title.is_empty() {
            let idx = self.current_col_idx;
            if let Some(col) = self.current_project_mut().columns.get_mut(idx) {
                col.title = title;
                self.save_with_feedback();
            }
        }
        if self.mode != InputMode::SaveConflict {
            self.mode = InputMode::Normal;
        }
    }

    pub fn trigger_delete_column(&mut self) {
        if self.current_project().columns.is_empty() {
            return;
        }
        self.mode = InputMode::ColumnDelete;
    }

    pub fn confirm_delete_column(&mut self) {
        let idx = self.current_col_idx;
        let project = self.current_project_mut();

        if idx < project.columns.len() {
            project.columns.remove(idx);
            if idx >= project.columns.len() {
                if project.columns.is_empty() {
                    self.current_col_idx = 0;
                } else {
                    self.current_col_idx = project.columns.len() - 1;
                }
            } else {
                self.current_col_idx = idx;
            }
            self.current_card_idx = 0;
            self.save_with_feedback();
        }
        if self.mode != InputMode::SaveConflict {
            self.mode = InputMode::Normal;
        }
    }

    pub fn move_column_left(&mut self) {
        let idx = self.current_col_idx;
        if idx > 0 {
            let project = self.current_project_mut();
            project.columns.swap(idx, idx - 1);
            self.current_col_idx -= 1;
            self.save_with_feedback();
        }
    }

    pub fn move_column_right(&mut self) {
        let idx = self.current_col_idx;
        let project = self.current_project_mut();
        if idx + 1 < project.columns.len() {
            project.columns.swap(idx, idx + 1);
            self.current_col_idx += 1;
            self.save_with_feedback();
        }
    }

    // --- Project Operations ---

    pub fn start_rename_project(&mut self) {
        self.prompt_input = self.current_project().name.clone();
        self.mode = InputMode::ProjectRename;
    }

    pub fn confirm_rename_project(&mut self) {
        let name = self.prompt_input.trim().to_string();
        if !name.is_empty() {
            self.current_project_mut().name = name;
            self.save_with_feedback();
        }
        if self.mode != InputMode::SaveConflict {
            self.mode = InputMode::Normal;
        }
    }

    // --- Card Movement Logic ---

    /// Moves a card from one column to another.
    /// Used for board organization and workflow progression (e.g., Todo -> Done).
    fn move_card_internal(&mut self, from_col: usize, to_col: usize) {
        let card_idx = self.current_card_idx;
        let card = {
            let project = self.current_project_mut();
            // Validate both columns before removing: the card must never be
            // detached from its column without a destination.
            if from_col >= project.columns.len() || to_col >= project.columns.len() {
                return;
            }
            let from_column = &mut project.columns[from_col];
            if card_idx >= from_column.cards.len() {
                return;
            }
            from_column.cards.remove(card_idx)
        };

        {
            let project = self.current_project_mut();
            let Some(to_column) = project.columns.get_mut(to_col) else {
                return;
            };
            to_column.cards.push(card);
        }

        self.current_col_idx = to_col;
        let new_len = self
            .current_project()
            .columns
            .get(to_col)
            .map(|c| c.cards.len())
            .unwrap_or(0);
        self.current_card_idx = if new_len > 0 { new_len - 1 } else { 0 };
        self.save_with_feedback();
    }

    pub fn move_card_up(&mut self) {
        if !self.filter_query.is_empty() {
            self.set_status("Clear the filter before reordering cards".into(), false);
            return;
        }
        if !self.selected_card_visible() {
            return;
        }
        let col_idx = self.current_col_idx;
        let card_idx = self.current_card_idx;
        let Some(col) = self.current_project_mut().columns.get_mut(col_idx) else {
            return;
        };

        if card_idx > 0 {
            col.cards.swap(card_idx, card_idx - 1);
            self.current_card_idx -= 1;
            self.save_with_feedback();
        }
    }

    pub fn move_card_down(&mut self) {
        if !self.filter_query.is_empty() {
            self.set_status("Clear the filter before reordering cards".into(), false);
            return;
        }
        if !self.selected_card_visible() {
            return;
        }
        let col_idx = self.current_col_idx;
        let card_idx = self.current_card_idx;
        let Some(col) = self.current_project_mut().columns.get_mut(col_idx) else {
            return;
        };

        if card_idx + 1 < col.cards.len() {
            col.cards.swap(card_idx, card_idx + 1);
            self.current_card_idx += 1;
            self.save_with_feedback();
        }
    }

    pub fn move_card_left(&mut self) {
        let current_col_idx = self.current_col_idx;
        if current_col_idx == 0 || !self.selected_card_visible() {
            return;
        }
        self.move_card_internal(current_col_idx, current_col_idx - 1);
    }

    pub fn move_card_right(&mut self) {
        let current_col_idx = self.current_col_idx;
        let num_cols = self.current_project().columns.len();
        if current_col_idx + 1 >= num_cols || !self.selected_card_visible() {
            return;
        }
        self.move_card_internal(current_col_idx, current_col_idx + 1);
    }

    // --- Card Deletion ---

    pub fn trigger_delete(&mut self) {
        if self.selected_card_visible() {
            self.mode = InputMode::DeleteConfirmation;
        }
    }

    pub fn confirm_delete(&mut self) {
        let col_idx = self.current_col_idx;
        let card_idx = self.current_card_idx;
        let mut removed = false;
        if let Some(col) = self.current_project_mut().columns.get_mut(col_idx)
            && card_idx < col.cards.len()
        {
            col.cards.remove(card_idx);
            removed = true;
        }

        if removed {
            self.clamp_card_selection();
            self.snap_selection_to_visible();
            self.save_with_feedback();
        }
        if self.mode != InputMode::SaveConflict {
            self.mode = InputMode::Normal;
        }
    }

    pub fn cancel_delete(&mut self) {
        self.mode = InputMode::Normal;
    }

    // --- Editing (Delegates to EditState) ---

    pub fn start_new_card(&mut self) {
        // A card has nowhere to go when the project has no columns:
        // opening the editor would just panic on save.
        if self.current_project().columns.is_empty() {
            self.set_status("Create a column first (press 'c')".into(), false);
            return;
        }
        let mut state = EditState::new();
        state.known_tags_snapshot = self.data.known_tags.clone();
        state.known_categories_snapshot = self.data.known_categories.clone();
        self.edit_state = Some(state);
        self.mode = InputMode::Editing;
    }

    pub fn start_edit_card(&mut self) {
        let Some(col) = self.current_project().columns.get(self.current_col_idx) else {
            // No columns at all: surface the hint instead of doing nothing.
            self.start_new_card();
            return;
        };
        if col.cards.is_empty() {
            self.start_new_card();
            return;
        }
        // Never open the editor on a card hidden by the active filter.
        if !self.selected_card_visible() {
            return;
        }
        if let Some(card) = col.cards.get(self.current_card_idx) {
            let mut state = EditState::from_card(card);
            state.known_tags_snapshot = self.data.known_tags.clone();
            state.known_categories_snapshot = self.data.known_categories.clone();
            self.edit_state = Some(state);
            self.mode = InputMode::Editing;
        }
    }

    pub fn cancel_edit(&mut self) {
        if let Some(state) = self.edit_state.take() {
            self.data.known_tags = state.known_tags_snapshot;
            self.data.known_categories = state.known_categories_snapshot;
        }
        self.mode = InputMode::Normal;
    }

    pub fn save_edit(&mut self) {
        if let Some(state) = self.edit_state.take() {
            // 1. Capture the values we need from state BEFORE consuming it
            let is_new = state.is_new_card;

            // 2. Consume the state to create the card
            let new_card = state.into_card();

            let col_idx = self.current_col_idx;
            let card_idx = self.current_card_idx;

            {
                let project = self.current_project_mut();
                if let Some(col) = project.columns.get_mut(col_idx) {
                    if is_new {
                        col.cards.push(new_card);
                    } else if card_idx < col.cards.len() {
                        col.cards[card_idx] = new_card;
                    }
                }
            }

            if is_new {
                let len = self
                    .current_project()
                    .columns
                    .get(col_idx)
                    .map(|c| c.cards.len())
                    .unwrap_or(0);
                if len > 0 {
                    self.current_card_idx = len - 1;
                }
            }
            self.save_with_feedback();
        }
        if self.mode != InputMode::SaveConflict {
            self.mode = InputMode::Normal;
        }
    }

    pub fn is_edit_dirty(&self) -> bool {
        self.edit_state.as_ref().is_some_and(|state| {
            state.is_dirty()
                || state.known_tags_snapshot != self.data.known_tags
                || state.known_categories_snapshot != self.data.known_categories
        })
    }

    pub fn get_focused_field(&self) -> Option<EditField> {
        self.edit_state.as_ref().map(|s| s.focused_field)
    }

    // --- Delegation to EditState ---

    pub fn edit_input_char(&mut self, c: char) {
        if let Some(state) = &mut self.edit_state {
            if state.focused_field == EditField::Description && !state.description_edit_mode {
                return;
            }

            // The cursor may sit on a non-char boundary if text was edited
            // externally; inserting there would panic.
            state.snap_cursor_boundary();

            let text = match state.focused_field {
                EditField::Title => &mut state.title,
                EditField::Category | EditField::Tags => return,
                EditField::DueDate => &mut state.due_date,
                EditField::Description => &mut state.description,
            };

            let char_to_insert = if c == '\r' { '\n' } else { c };

            if state.cursor_position >= text.len() {
                text.push(char_to_insert);
            } else {
                text.insert(state.cursor_position, char_to_insert);
            }
            state.cursor_position += char_to_insert.len_utf8();
        }
    }

    pub fn edit_input_tab(&mut self) {
        if let Some(state) = &mut self.edit_state {
            if state.focused_field == EditField::Description && state.description_edit_mode {
                state.snap_cursor_boundary();
                let text = &mut state.description;
                if state.cursor_position >= text.len() {
                    text.push_str("  ");
                } else {
                    text.insert_str(state.cursor_position, "  ");
                }
                state.cursor_position += 2;
            } else {
                self.cycle_edit_field(false);
            }
        }
    }

    pub fn edit_input_backspace(&mut self) {
        if let Some(state) = &mut self.edit_state {
            if state.focused_field == EditField::Description && !state.description_edit_mode {
                return;
            }

            let text = match state.focused_field {
                EditField::Title => &mut state.title,
                EditField::Category | EditField::Tags => return,
                EditField::DueDate => &mut state.due_date,
                EditField::Description => &mut state.description,
            };

            if state.cursor_position > 0 && !text.is_empty() {
                let char_indices = text.char_indices();
                let mut prev_idx = 0;
                for (idx, _) in char_indices {
                    if idx >= state.cursor_position {
                        break;
                    }
                    prev_idx = idx;
                }
                text.remove(prev_idx);
                state.cursor_position = prev_idx;
            }
        }
    }

    /// Logic for cycling through fields (Title, Category, Tags, etc.) inside the card editor.
    pub fn cycle_edit_field(&mut self, reverse: bool) {
        if let Some(state) = &mut self.edit_state {
            if state.focused_field == EditField::Description && state.description_edit_mode {
                return;
            }

            // Simple state machine for field focusing
            state.focused_field = if reverse {
                match state.focused_field {
                    EditField::Title => EditField::Description,
                    EditField::Category => EditField::Title,
                    EditField::Tags => EditField::Category,
                    EditField::DueDate => EditField::Tags,
                    EditField::Description => EditField::DueDate,
                }
            } else {
                match state.focused_field {
                    EditField::Title => EditField::Category,
                    EditField::Category => EditField::Tags,
                    EditField::Tags => EditField::DueDate,
                    EditField::DueDate => EditField::Description,
                    EditField::Description => EditField::Title,
                }
            };

            // Reset cursor and scroll when switching fields
            let text_len = match state.focused_field {
                EditField::Title => state.title.len(),
                EditField::Category => state.category.len(),
                EditField::Tags => 0,
                EditField::DueDate => state.due_date.len(),
                EditField::Description => state.description.len(),
            };
            state.cursor_position = text_len;
            state.scroll_x = 0;
            state.scroll_y = 0;
            // Keep insert-mode consistent with the field: cycling into the
            // Description while editing must leave text input enabled,
            // otherwise keystrokes are silently dropped.
            state.description_edit_mode =
                state.is_editing_field && state.focused_field == EditField::Description;
        }
    }

    pub fn move_cursor_up(&mut self) {
        if let Some(state) = &mut self.edit_state {
            state.move_cursor_up();
        }
    }

    pub fn move_cursor_down(&mut self) {
        if let Some(state) = &mut self.edit_state {
            state.move_cursor_down();
        }
    }

    pub fn move_cursor_left(&mut self) {
        if let Some(state) = &mut self.edit_state
            && state.cursor_position > 0
        {
            let text = match state.focused_field {
                EditField::Title => &state.title,
                EditField::Category => &state.category,
                EditField::Tags => "",
                EditField::DueDate => &state.due_date,
                EditField::Description => &state.description,
            };

            let char_indices = text.char_indices();
            let mut prev_idx = 0;
            for (idx, _) in char_indices {
                if idx >= state.cursor_position {
                    break;
                }
                prev_idx = idx;
            }
            state.cursor_position = prev_idx;
        }
    }

    pub fn move_cursor_right(&mut self) {
        if let Some(state) = &mut self.edit_state {
            state.snap_cursor_boundary();
            let text = match state.focused_field {
                EditField::Title => &state.title,
                EditField::Category => &state.category,
                EditField::Tags => "",
                EditField::DueDate => &state.due_date,
                EditField::Description => &state.description,
            };

            // Move to the next char boundary (byte offsets must never land
            // inside a multi-byte char).
            state.cursor_position = text
                .char_indices()
                .map(|(i, _)| i)
                .find(|i| *i > state.cursor_position)
                .unwrap_or(text.len());
        }
    }

    pub fn move_cursor_home(&mut self) {
        if let Some(state) = &mut self.edit_state {
            if state.focused_field == EditField::Description {
                state.snap_cursor_boundary();
                let text = &state.description;
                let last_newline = text[..state.cursor_position]
                    .rfind('\n')
                    .map(|i| i + 1)
                    .unwrap_or(0);
                state.cursor_position = last_newline;
            } else {
                state.cursor_position = 0;
            }
        }
    }

    pub fn move_cursor_end(&mut self) {
        if let Some(state) = &mut self.edit_state {
            state.snap_cursor_boundary();
            let text = match state.focused_field {
                EditField::Title => &state.title,
                EditField::Category => &state.category,
                EditField::Tags => "",
                EditField::DueDate => &state.due_date,
                EditField::Description => &state.description,
            };

            if state.focused_field == EditField::Description {
                let next_newline = text[state.cursor_position..]
                    .find('\n')
                    .map(|i| state.cursor_position + i)
                    .unwrap_or(text.len());
                state.cursor_position = next_newline;
            } else {
                state.cursor_position = text.len();
            }
        }
    }

    // --- Modal Logic ---

    pub fn trigger_exit_modal(&mut self) {
        self.previous_mode = Some(self.mode);
        self.mode = InputMode::ExitingModal;
    }

    pub fn confirm_exit_save(&mut self) {
        self.save_edit();
        self.previous_mode = None;
    }

    pub fn confirm_exit_discard(&mut self) {
        self.cancel_edit();
        self.previous_mode = None;
    }

    pub fn cancel_exit_modal(&mut self) {
        if let Some(prev) = self.previous_mode {
            self.mode = prev;
        } else {
            self.mode = InputMode::Normal;
        }
        self.previous_mode = None;
    }

    // --- Prompt Input Helpers ---
    // These methods manage the `prompt_input` string buffer.
    // This buffer is shared across Rename Board, Rename Column, and New Column
    // modes to avoid allocating multiple temporary strings.
    pub fn prompt_input_char(&mut self, c: char) {
        self.prompt_input.push(c);
    }

    pub fn prompt_input_backspace(&mut self) {
        self.prompt_input.pop();
    }

    pub fn cancel_prompt(&mut self) {
        self.mode = InputMode::Normal;
    }

    // --- Tag Selector (Delegates to TagSelectorState) ---

    // These methods handle the transition between InputModes and initialize
    // the temporary "Sub-States" needed for complex interactions like
    // searching for tags or choosing categories.

    pub fn open_selector(&mut self, mode: SelectorType) {
        if let Some(edit_state) = &self.edit_state {
            let (available, current) = match mode {
                SelectorType::Tag => (
                    self.data.known_tags.clone(),
                    edit_state.tags.iter().map(|t| t.name.clone()).collect(),
                ),
                SelectorType::Category => (
                    self.data.known_categories.clone(),
                    if edit_state.category.is_empty() {
                        vec![]
                    } else {
                        vec![edit_state.category.clone()]
                    },
                ),
            };

            self.selector_state = Some(SelectorState::new(mode, available, current));
            self.mode = InputMode::Selector;
        }
    }

    pub fn close_selector(&mut self) {
        self.selector_state = None;
        self.mode = InputMode::Editing;
    }

    pub fn selector_confirm(&mut self) {
        if let Some(selector) = &self.selector_state
            && let Some(edit_state) = &mut self.edit_state
        {
            match selector.mode {
                SelectorType::Tag => {
                    // Keep deliberate card-level color overrides. Newly selected
                    // registry tags inherit their color instead of freezing a copy.
                    let mut new_tags = Vec::new();
                    for name in &selector.selected_items {
                        let color = edit_state
                            .tags
                            .iter()
                            .find(|t| t.name == *name)
                            .and_then(|t| t.color.clone());
                        new_tags.push(Tag {
                            name: name.clone(),
                            color,
                        });
                    }
                    edit_state.tags = new_tags;
                }
                SelectorType::Category => {
                    if let Some(first) = selector.selected_items.first() {
                        edit_state.category = first.clone();
                    } else if !selector.search_query.is_empty()
                        && selector.get_filtered_items().is_empty()
                    {
                        // Allow creating new category on confirm if list is empty but query exists.
                        // Register it so it gets a stable color and appears in
                        // future selector lists.
                        let name = selector.search_query.clone();
                        if !self.data.known_categories.iter().any(|c| c.name == name) {
                            let color =
                                KanbanData::get_next_color(self.data.known_categories.len());
                            self.data.known_categories.push(Tag {
                                name: name.clone(),
                                color: Some(color),
                            });
                        }
                        edit_state.category = name;
                    } else {
                        edit_state.category.clear();
                    }
                }
            }
        }
        self.close_selector();
    }

    pub fn selector_toggle_or_create(&mut self) {
        // We need to mutate data, so we extract what we need first
        let (mode, query, current_idx) = if let Some(s) = &self.selector_state {
            (s.mode, s.search_query.clone(), s.current_index)
        } else {
            return;
        };

        let filtered = self.get_filtered_selector_items();

        // CASE 1: Create New Item
        if !query.is_empty() && current_idx == filtered.len() {
            let color = KanbanData::get_next_color(match mode {
                SelectorType::Tag => self.data.known_tags.len(),
                SelectorType::Category => self.data.known_categories.len(),
            });

            let new_item = Tag {
                name: query.clone(),
                color: Some(color),
            };

            match mode {
                SelectorType::Tag => self.data.known_tags.push(new_item.clone()),
                SelectorType::Category => self.data.known_categories.push(new_item.clone()),
            }

            // Auto-select the new item
            if let Some(s) = &mut self.selector_state {
                s.available_items.push(new_item);
                s.search_query.clear();
                s.current_index = 0; // Reset

                match mode {
                    SelectorType::Tag => s.selected_items.push(query),
                    SelectorType::Category => {
                        s.selected_items.clear(); // Single select
                        s.selected_items.push(query);
                    }
                }
            }
            return;
        }

        // CASE 2: Toggle Existing Item
        if let Some((_, item)) = filtered.get(current_idx)
            && let Some(s) = &mut self.selector_state
        {
            match mode {
                SelectorType::Tag => {
                    if let Some(pos) = s.selected_items.iter().position(|x| x == &item.name) {
                        s.selected_items.remove(pos);
                    } else {
                        s.selected_items.push(item.name.clone());
                    }
                }
                SelectorType::Category => {
                    if s.selected_items.iter().any(|x| x == &item.name) {
                        s.selected_items.clear();
                    } else {
                        s.selected_items.clear(); // Single select
                        s.selected_items.push(item.name.clone());
                    }
                }
            }
        }
    }

    pub fn selector_delete_item(&mut self) {
        let (mode, current_idx) = if let Some(s) = &self.selector_state {
            (s.mode, s.current_index)
        } else {
            return;
        };

        let filtered = self.get_filtered_selector_items();

        if let Some((_real_idx, item)) = filtered.get(current_idx) {
            // Remove from global known lists
            match mode {
                SelectorType::Tag => {
                    // Find index in known_tags based on name to be safe
                    if let Some(pos) = self
                        .data
                        .known_tags
                        .iter()
                        .position(|t| t.name == item.name)
                    {
                        self.data.known_tags.remove(pos);
                    }
                }
                SelectorType::Category => {
                    if let Some(pos) = self
                        .data
                        .known_categories
                        .iter()
                        .position(|t| t.name == item.name)
                    {
                        self.data.known_categories.remove(pos);
                    }
                }
            }

            // Update state
            if let Some(s) = &mut self.selector_state {
                // Remove from available
                if let Some(pos) = s.available_items.iter().position(|t| t.name == item.name) {
                    s.available_items.remove(pos);
                }
                // Remove from selected if it was selected
                if let Some(pos) = s.selected_items.iter().position(|n| n == &item.name) {
                    s.selected_items.remove(pos);
                }
                // Adjust cursor against the *filtered* list (it may be shorter
                // than the full list while a search query is active), keeping
                // the "+ Create" virtual entry reachable when a query is set.
                let filtered_len = s.get_filtered_items().len();
                let limit = if s.search_query.is_empty() {
                    filtered_len.saturating_sub(1)
                } else {
                    filtered_len
                };
                if s.current_index > limit {
                    s.current_index = limit;
                }
            }
        }
    }

    pub fn get_filtered_selector_items(&self) -> Vec<(usize, Tag)> {
        self.selector_state
            .as_ref()
            .map(|s| s.get_filtered_items())
            .unwrap_or_default()
    }

    pub fn selector_next(&mut self) {
        if let Some(s) = &mut self.selector_state {
            let count = s.get_filtered_items().len();
            let limit = if !s.search_query.is_empty() {
                count
            } else {
                count.saturating_sub(1)
            };
            if s.current_index < limit {
                s.current_index += 1;
            }
        }
    }

    pub fn selector_prev(&mut self) {
        if let Some(s) = &mut self.selector_state
            && s.current_index > 0
        {
            s.current_index -= 1;
        }
    }

    pub fn selector_input_char(&mut self, c: char) {
        if let Some(s) = &mut self.selector_state {
            s.search_query.push(c);
            s.current_index = 0;
        }
    }

    pub fn selector_backspace(&mut self) {
        if let Some(s) = &mut self.selector_state {
            s.search_query.pop();
            s.current_index = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::domain::kanban::Card;

    use super::*;

    // Helper to create a test app in memory
    fn create_test_app() -> (App, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kbb.yaml");
        let mut app = App::new(path).unwrap();
        // Clear default data for clean testing
        app.data.projects[0].columns.clear();
        app.data.projects[0].columns.push(Column {
            title: "Col 1".into(),
            cards: vec![],
            scroll_offset: 0,
        });
        app.data.projects[0].columns.push(Column {
            title: "Col 2".into(),
            cards: vec![],
            scroll_offset: 0,
        });
        (app, dir)
    }

    #[test]
    fn test_external_editor_integration() {
        let (mut app, _dir) = create_test_app();
        // Add card to Col 1 (index 0)
        app.data.projects[0].columns[0].cards.push(Card {
            title: "T".into(),
            description: "Old".into(),
            category: None,
            tags: vec![],
            due_date: None,
        });

        // Select the card
        app.current_col_idx = 0;
        app.current_card_idx = 0;

        app.start_edit_card();

        // Focus description
        app.edit_state.as_mut().unwrap().focused_field = EditField::Description;

        // Trigger editor
        app.open_external_editor();

        // Check if content was updated
        assert!(
            app.edit_state
                .unwrap()
                .description
                .contains("[Edited Externally]")
        );
    }

    #[test]
    fn test_navigation_clamping() {
        let (mut app, _dir) = create_test_app();
        // Add 2 cards to Col 1
        app.data.projects[0].columns[0].cards.push(Card {
            title: "A".into(),
            description: "".into(),
            category: None,
            tags: vec![],
            due_date: None,
        });
        app.data.projects[0].columns[0].cards.push(Card {
            title: "B".into(),
            description: "".into(),
            category: None,
            tags: vec![],
            due_date: None,
        });

        // Test Card Navigation
        assert_eq!(app.current_card_idx, 0);
        app.next_card();
        assert_eq!(app.current_card_idx, 1);
        app.next_card();
        assert_eq!(app.current_card_idx, 1); // Should clamp at end

        // Test Column Navigation
        assert_eq!(app.current_col_idx, 0);
        app.next_column();
        assert_eq!(app.current_col_idx, 1);

        // When switching to empty column, card idx should be 0
        assert_eq!(app.current_card_idx, 0);
    }

    #[test]
    fn test_move_card_right() {
        let (mut app, _dir) = create_test_app();
        let card = Card {
            title: "MoveMe".into(),
            description: "".into(),
            category: None,
            tags: vec![],
            due_date: None,
        };
        app.data.projects[0].columns[0].cards.push(card);

        assert_eq!(app.data.projects[0].columns[0].cards.len(), 1);
        assert_eq!(app.data.projects[0].columns[1].cards.len(), 0);

        app.move_card_right();

        assert_eq!(app.data.projects[0].columns[0].cards.len(), 0);
        assert_eq!(app.data.projects[0].columns[1].cards.len(), 1);
        assert_eq!(app.data.projects[0].columns[1].cards[0].title, "MoveMe");
    }

    #[test]
    fn test_move_column() {
        let (mut app, _dir) = create_test_app();
        // Col 1 is index 0, Col 2 is index 1

        app.current_col_idx = 0;
        app.move_column_right();

        // "Col 2" should now be at index 0
        assert_eq!(app.data.projects[0].columns[0].title, "Col 2");
        assert_eq!(app.data.projects[0].columns[1].title, "Col 1");
        // Focus should follow the moved column (now at index 1)
        assert_eq!(app.current_col_idx, 1);
    }

    #[test]
    fn test_filtering() {
        let (mut app, _dir) = create_test_app();
        let card1 = Card {
            title: "Fix Bug".into(),
            description: "".into(),
            category: None,
            tags: vec![],
            due_date: None,
        };
        let card2 = Card {
            title: "New Feature".into(),
            description: "".into(),
            category: Some("Backend".into()),
            tags: vec![],
            due_date: None,
        };

        // Test Title Match
        app.filter_query = "bug".into();
        assert!(app.card_matches_filter(&card1));
        assert!(!app.card_matches_filter(&card2));

        // Test Category Match
        app.filter_query = "back".into();
        assert!(!app.card_matches_filter(&card1));
        assert!(app.card_matches_filter(&card2));
    }

    #[test]
    fn test_delete_column_logic() {
        let (mut app, _dir) = create_test_app();
        assert_eq!(app.data.projects[0].columns.len(), 2);

        app.current_col_idx = 0;
        app.confirm_delete_column(); // Logic extracted from UI event handler

        assert_eq!(app.data.projects[0].columns.len(), 1);
        assert_eq!(app.data.projects[0].columns[0].title, "Col 2");
    }

    #[test]
    fn test_edit_state_cursor_movement() {
        let mut state = EditState::new();
        state.focused_field = EditField::Description;
        state.description = "Line 1\nLine 2".into();

        // Start at 0
        assert_eq!(state.cursor_position, 0);

        // Move Down
        state.move_cursor_down();
        // Should be at start of Line 2 (Length of "Line 1" + "\n" = 7)
        assert_eq!(state.cursor_position, 7);

        // Move Up
        state.move_cursor_up();
        assert_eq!(state.cursor_position, 0);
    }

    #[test]
    fn test_text_editing_logic() {
        let (mut app, _dir) = create_test_app();
        app.start_new_card();

        // 1. Typing Title
        app.edit_input_char('H');
        app.edit_input_char('i');
        assert_eq!(app.edit_state.as_ref().unwrap().title, "Hi");

        // 2. Backspace
        app.edit_input_backspace();
        assert_eq!(app.edit_state.as_ref().unwrap().title, "H");

        // 3. Cycle Fields
        app.cycle_edit_field(false); // To Category
        assert_eq!(
            app.edit_state.as_ref().unwrap().focused_field,
            EditField::Category
        );

        app.cycle_edit_field(false); // To Tags
        app.cycle_edit_field(false); // To DueDate
        app.cycle_edit_field(false); // To Description
        assert_eq!(
            app.edit_state.as_ref().unwrap().focused_field,
            EditField::Description
        );

        // 4. Description Editing
        app.edit_state.as_mut().unwrap().description_edit_mode = true;
        app.edit_input_char('A');
        app.edit_input_char('\n');
        app.edit_input_char('B');
        assert_eq!(app.edit_state.as_ref().unwrap().description, "A\nB");

        // 5. Cursor Movement in Description
        app.move_cursor_up();
        // Should be at 'A' (index 0) or end of line 1 depending on implementation details,
        // but definitely not index 3 ('B')
        assert!(app.edit_state.as_ref().unwrap().cursor_position < 3);
    }

    #[test]
    fn test_column_operations() {
        let (mut app, _dir) = create_test_app();

        // New Column
        app.start_new_column();
        assert_eq!(app.mode, InputMode::ColumnNew);
        app.prompt_input = "New Col".into();
        app.confirm_new_column();
        assert_eq!(app.data.projects[0].columns.len(), 3);
        assert_eq!(app.data.projects[0].columns[2].title, "New Col");

        // Rename Column
        app.current_col_idx = 2;
        app.start_rename_column();
        assert_eq!(app.prompt_input, "New Col");
        app.prompt_input = "Renamed".into();
        app.confirm_rename_column();
        assert_eq!(app.data.projects[0].columns[2].title, "Renamed");
    }

    #[test]
    fn test_tag_selector_logic() {
        let (mut app, _dir) = create_test_app();
        app.start_new_card();
        app.open_selector(SelectorType::Tag);

        assert!(app.selector_state.is_some());

        // Filter
        app.selector_input_char('b');
        app.selector_input_char('u');
        let filtered = app.get_filtered_selector_items();
        assert!(
            filtered
                .iter()
                .any(|(_, t)| t.name.to_lowercase().contains("bug"))
        );

        // Create New Tag logic
        app.selector_state.as_mut().unwrap().search_query = "NewTag".into();
        app.selector_state.as_mut().unwrap().current_index =
            app.get_filtered_selector_items().len(); // Select "Create New"
        app.selector_toggle_or_create();

        assert!(app.data.known_tags.iter().any(|t| t.name == "NewTag"));
    }

    #[test]
    fn test_card_movement_vertical_boundaries() {
        let (mut app, _dir) = create_test_app();
        // Add 3 cards
        let col = &mut app.data.projects[0].columns[0];
        col.cards.push(Card {
            title: "1".into(),
            description: "".into(),
            category: None,
            tags: vec![],
            due_date: None,
        });
        col.cards.push(Card {
            title: "2".into(),
            description: "".into(),
            category: None,
            tags: vec![],
            due_date: None,
        });
        col.cards.push(Card {
            title: "3".into(),
            description: "".into(),
            category: None,
            tags: vec![],
            due_date: None,
        });

        // Select middle
        app.current_card_idx = 1;

        // Move Up
        app.move_card_up();
        assert_eq!(app.current_card_idx, 0);
        assert_eq!(app.data.projects[0].columns[0].cards[0].title, "2");

        // Move Up again (Boundary check - should do nothing)
        app.move_card_up();
        assert_eq!(app.current_card_idx, 0);
        assert_eq!(app.data.projects[0].columns[0].cards[0].title, "2");

        // Move Down to bottom
        app.move_card_down(); // idx 1
        app.move_card_down(); // idx 2
        assert_eq!(app.current_card_idx, 2);

        // Move Down again (Boundary check)
        app.move_card_down();
        assert_eq!(app.current_card_idx, 2);
    }

    #[test]
    fn test_card_movement_horizontal_boundaries() {
        let (mut app, _dir) = create_test_app();

        // create_test_app initializes columns as empty.
        app.data.projects[0].columns[0].cards.push(Card {
            title: "MoveMe".into(),
            description: "".into(),
            category: None,
            tags: vec![],
            due_date: None,
        });

        // Try moving left from Col 0 (Boundary)
        app.current_col_idx = 0;
        app.move_card_left();
        assert_eq!(app.current_col_idx, 0); // Should stay

        // Move right to Col 1
        app.move_card_right();
        assert_eq!(app.current_col_idx, 1);

        // Try moving right from Col 1 (Boundary - assuming only 2 cols)
        app.move_card_right();
        assert_eq!(app.current_col_idx, 1); // Should stay
    }

    #[test]
    fn test_cycle_edit_field_reverse() {
        let (mut app, _dir) = create_test_app();
        app.start_new_card();

        // Default is Title
        assert_eq!(
            app.edit_state.as_ref().unwrap().focused_field,
            EditField::Title
        );

        // Reverse Cycle
        app.cycle_edit_field(true); // To Description
        assert_eq!(
            app.edit_state.as_ref().unwrap().focused_field,
            EditField::Description
        );

        app.cycle_edit_field(true); // To DueDate
        assert_eq!(
            app.edit_state.as_ref().unwrap().focused_field,
            EditField::DueDate
        );
    }

    #[test]
    fn test_view_scrolling() {
        let (mut app, _dir) = create_test_app();
        app.open_detail_view();

        assert_eq!(app.view_scroll_y, 0);

        app.view_scroll_down();
        assert_eq!(app.view_scroll_y, 1);

        app.view_scroll_up();
        assert_eq!(app.view_scroll_y, 0);

        app.view_scroll_up(); // Boundary
        assert_eq!(app.view_scroll_y, 0);
    }

    #[test]
    fn test_delete_empty_column_guard() {
        let (mut app, _dir) = create_test_app();
        // Clear all columns
        app.data.projects[0].columns.clear();

        // Trigger delete on empty project
        app.trigger_delete_column();
        assert_eq!(app.mode, InputMode::Normal); // Should not enter delete mode
    }

    #[test]
    fn test_cursor_movement_all_fields() {
        let (mut app, _dir) = create_test_app();
        app.start_new_card();

        // Helper to test a specific field
        fn test_field(app: &mut App, field: EditField) {
            app.edit_state.as_mut().unwrap().focused_field = field;
            app.edit_state.as_mut().unwrap().cursor_position = 0;

            if field == EditField::Description {
                app.edit_state.as_mut().unwrap().description_edit_mode = true;
            }

            // Type 'A'
            app.edit_input_char('A');
            assert_eq!(app.edit_state.as_ref().unwrap().cursor_position, 1);

            // Move Left
            app.move_cursor_left();
            assert_eq!(app.edit_state.as_ref().unwrap().cursor_position, 0);

            // Move Right
            app.move_cursor_right();
            assert_eq!(app.edit_state.as_ref().unwrap().cursor_position, 1);

            // Move Home
            app.move_cursor_home();
            assert_eq!(app.edit_state.as_ref().unwrap().cursor_position, 0);

            // Move End
            app.move_cursor_end();
            assert_eq!(app.edit_state.as_ref().unwrap().cursor_position, 1);

            // Backspace
            app.edit_input_backspace();
            assert_eq!(app.edit_state.as_ref().unwrap().cursor_position, 0);
        }

        // Test all direct-text fields; Category and Tags are selector-only.
        test_field(&mut app, EditField::Title);
        test_field(&mut app, EditField::DueDate);

        // Description is special (multiline)
        test_field(&mut app, EditField::Description);
    }

    #[test]
    fn test_external_editor_logic() {
        // We can't easily test the actual Command::spawn in unit tests without mocking,
        // but we can test the guards.
        let (mut app, _dir) = create_test_app();

        // 1. Should fail if empty column
        app.data.projects[0].columns[0].cards.clear();
        app.open_external_editor(); // Should return early

        // 2. Should fail if not in Normal/View mode
        app.mode = InputMode::Editing;
        app.open_external_editor(); // Should return early
    }

    #[test]
    fn test_external_editor_abort_preserves_description() {
        let (mut app, _dir) = create_test_app();
        app.start_new_card();
        {
            let state = app.edit_state.as_mut().unwrap();
            state.focused_field = EditField::Description;
            state.description = "Original".into();
        }

        app.open_external_editor_with_runner("broken-editor", |file| {
            std::fs::write(file, "Partial edit").unwrap();
            false
        });

        assert_eq!(app.edit_state.as_ref().unwrap().description, "Original");
        assert!(
            app.status_message
                .as_deref()
                .is_some_and(|msg| msg.contains("Editor failed or was aborted"))
        );
    }

    #[test]
    fn test_external_editor_read_failure_preserves_description() {
        let (mut app, _dir) = create_test_app();
        app.start_new_card();
        {
            let state = app.edit_state.as_mut().unwrap();
            state.focused_field = EditField::Description;
            state.description = "Original".into();
        }

        app.open_external_editor_with_runner("deleting-editor", |file| {
            std::fs::remove_file(file).unwrap();
            true
        });

        assert_eq!(app.edit_state.as_ref().unwrap().description, "Original");
        assert_eq!(
            app.status_message.as_deref(),
            Some("Failed to read editor output")
        );
    }

    #[test]
    fn test_view_card_external_edit_reaches_save_conflict() {
        let (mut app, _dir) = create_test_app();
        app.data.projects[0].columns[0].cards.push(Card {
            title: "T".into(),
            description: "Original".into(),
            category: None,
            tags: vec![],
            due_date: None,
        });
        assert!(app.save_with_feedback());
        std::fs::write(
            &app.filepath,
            "projects:
- name: External
  columns: []
known_tags: []
known_categories: []
",
        )
        .unwrap();

        app.open_detail_view();
        app.open_external_editor_with_runner("editor", |file| {
            std::fs::write(file, "Edited externally").unwrap();
            true
        });

        assert_eq!(app.mode, InputMode::SaveConflict);
        assert!(app.dirty_file);
        assert_eq!(
            app.data.projects[0].columns[0].cards[0].description,
            "Edited externally"
        );
    }

    #[test]
    fn test_coverage_booster() {
        let (mut app, _dir) = create_test_app();

        // 1. Test move_cursor_home/end on single line fields
        app.start_new_card();
        app.edit_state.as_mut().unwrap().focused_field = EditField::Title;
        app.edit_state.as_mut().unwrap().title = "Hello".to_string();
        app.edit_state.as_mut().unwrap().cursor_position = 2;

        app.move_cursor_home();
        assert_eq!(app.edit_state.as_ref().unwrap().cursor_position, 0);

        app.move_cursor_end();
        assert_eq!(app.edit_state.as_ref().unwrap().cursor_position, 5);

        // 2. Test edit_input_char with Carriage Return (\r)
        app.edit_state.as_mut().unwrap().focused_field = EditField::Description;
        app.edit_state.as_mut().unwrap().description_edit_mode = true;
        app.edit_state.as_mut().unwrap().cursor_position = 0;
        app.edit_input_char('\r'); // Should become \n
        assert_eq!(app.edit_state.as_ref().unwrap().description, "\n");

        // 3. Test confirm_delete on empty column (Guard clause)
        app.data.projects[0].columns[0].cards.clear();
        app.confirm_delete(); // Should not panic

        // 4. Test confirm_delete_column on empty project (Guard clause)
        app.data.projects[0].columns.clear();
        app.confirm_delete_column(); // Should not panic

        // 5. Test move_card_left/right on boundaries
        // Reset data
        let (mut fresh_app, _fresh_dir) = create_test_app();
        fresh_app.current_col_idx = 0;
        fresh_app.move_card_left(); // Should do nothing
        assert_eq!(fresh_app.current_col_idx, 0);

        fresh_app.current_col_idx = 1; // Last column
        fresh_app.move_card_right(); // Should do nothing
        assert_eq!(fresh_app.current_col_idx, 1);

        // 6. Test move_card_internal empty guard
        fresh_app.data.projects[0].columns[1].cards.clear();
        fresh_app.current_col_idx = 1;
        fresh_app.move_card_left(); // Should return early because no cards to move
        assert_eq!(fresh_app.data.projects[0].columns[0].cards.len(), 0); // Target unchanged
    }

    #[test]
    fn test_editor_command_parsing() {
        let path = std::path::Path::new("/tmp/f.md");

        // Plain editor
        let cmd = build_editor_command("vim", path).unwrap();
        assert_eq!(cmd.get_program(), "vim");

        // Editor with arguments (e.g. "code --wait")
        let cmd = build_editor_command("code --wait", path).unwrap();
        assert_eq!(cmd.get_program(), "code");
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args.len(), 2);
        assert_eq!(args[0], std::ffi::OsStr::new("--wait"));
        assert_eq!(args[1], path.as_os_str());

        // Quoted paths containing spaces stay one program argument.
        let cmd = build_editor_command("'/opt/my editor/bin/code' --wait", path).unwrap();
        assert_eq!(cmd.get_program(), "/opt/my editor/bin/code");
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args[0], std::ffi::OsStr::new("--wait"));

        // Empty or unterminated EDITOR values must not panic
        assert!(build_editor_command("   ", path).is_none());
        assert!(build_editor_command("'unterminated", path).is_none());
    }

    #[test]
    #[cfg(unix)]
    fn test_editor_nonzero_exit_is_failure() {
        let path = std::path::Path::new("scratch.md");
        assert!(!editor_exited_successfully("false", path));
        assert!(editor_exited_successfully("true", path));
    }

    #[test]
    fn test_secure_temp_file_is_owner_only_and_never_clobbers() {
        // Plant a collision at the first generated name: the temp file must
        // be created under a *different* name, and the existing file (which
        // an attacker could pre-create as symlink bait) must be untouched.
        let dir = tempfile::tempdir().unwrap();
        let collision = dir
            .path()
            .join(format!("kanbanban_edit_{}_0.md", std::process::id()));
        std::fs::write(&collision, "do not touch").unwrap();

        let mut next = 0;
        let (path, file) = create_secure_temp_file_in(dir.path(), "card body", || {
            let unique = next;
            next += 1;
            unique
        })
        .expect("temp file must be created");
        drop(file);

        assert_ne!(
            path, collision,
            "must retry under a different name on collision"
        );
        assert_eq!(
            std::fs::read_to_string(&collision).unwrap(),
            "do not touch",
            "existing file must never be overwritten"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "card body");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "temp file must be owner-only, got {mode:o}");
        }
    }

    #[test]
    fn test_tag_color_fallback_integration() {
        let (mut app, _dir) = create_test_app();
        // Add a tag with NO color to a card
        let tag = Tag {
            name: "GlobalTag".into(),
            color: None,
        };

        // Add definition to global
        app.data.known_tags.push(Tag {
            name: "GlobalTag".into(),
            color: Some("Blue".into()),
        });

        // The app logic uses data.get_tag_color, verify it works via app instance
        let color = app.data.get_tag_color(&tag);
        assert_eq!(color, ratatui::style::Color::Blue);
    }
}
