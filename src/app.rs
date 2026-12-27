//! The window: drive picker, folder tree, file list, file types and treemap.

use crate::scan::{self, Progress, Scan};
use crate::tree::{HARDLINK, LINK, NONE, Tree, human, thousands};
use crate::treemap::Treemap;
use crate::win::{self, Drive};
use eframe::egui::{
    self, Align2, Color32, FontId, Key, Pos2, Rect, Sense, Shape, Stroke, StrokeKind, Ui, pos2, vec2,
};
use rayon::prelude::*;
use std::cmp::Reverse;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

const ROW: f32 = 22.0;
const PALETTE: [Color32; 12] = [
    Color32::from_rgb(78, 121, 221),
    Color32::from_rgb(225, 87, 89),
    Color32::from_rgb(80, 175, 90),
    Color32::from_rgb(242, 160, 50),
    Color32::from_rgb(165, 105, 205),
    Color32::from_rgb(60, 185, 190),
    Color32::from_rgb(235, 205, 70),
    Color32::from_rgb(230, 125, 180),
    Color32::from_rgb(150, 110, 80),
    Color32::from_rgb(150, 200, 90),
    Color32::from_rgb(110, 165, 235),
    Color32::from_rgb(200, 110, 60),
];
const OTHER: Color32 = Color32::from_rgb(140, 145, 155);
const FOLDER: Color32 = Color32::from_rgb(235, 190, 85);

pub fn run(scan_now: Option<String>) -> eframe::Result {
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png")).expect("valid icon");
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("DriverViewer")
            .with_icon(icon)
            .with_inner_size([1200.0, 800.0])
            .with_min_inner_size([700.0, 450.0]),
        ..Default::default()
    };
    eframe::run_native("DriverViewer", options, Box::new(|cc| Ok(Box::new(App::new(&cc.egui_ctx, scan_now)))))
}

#[derive(Clone, Copy, PartialEq)]
enum Sort {
    Name,
    Size,
    Alloc,
    Files,
    Folders,
    Modified,
}

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Tree,
    Files,
}

enum Message {
    Scanned(std::io::Result<Box<Loaded>>),
    Deleted { node: u32, permanent: bool, result: Result<(), String> },
    Exported(Result<String, String>),
}

enum Action {
    Select(u32),
    /// Select, open the parents in the tree and scroll there.
    Reveal(u32),
    Toggle(u32),
    Zoom(u32),
    AskDelete { node: u32, permanent: bool },
}

/// A finished scan plus everything derived from it.
struct Loaded {
    scan: Scan,
    files: Vec<u32>,
    /// Extension ids, largest first.
    types: Vec<u32>,
    colors: Vec<Color32>,
}

impl Loaded {
    fn new(scan: Scan) -> Self {
        let files = scan.tree.files_by_size();
        let mut types: Vec<u32> = (0..scan.tree.exts.len() as u32).collect();
        types.sort_by_key(|&t| Reverse(scan.tree.exts[t as usize].alloc));
        let mut colors = vec![OTHER; types.len()];
        for (&t, &c) in types.iter().zip(&PALETTE) {
            colors[t as usize] = c;
        }
        Loaded { scan, files, types, colors }
    }
}

struct App {
    drives: Vec<Drive>,
    target: String,
    elevated: bool,
    send: Sender<Message>,
    receive: Receiver<Message>,
    scanning: Option<Arc<Progress>>,
    data: Option<Arc<Loaded>>,
    status: String,
    tab: Tab,
    // Tree tab
    expanded: HashSet<u32>,
    rows: Vec<(u32, u32)>,
    rows_dirty: bool,
    sort: Sort,
    ascending: bool,
    selected: u32,
    scroll_to_selected: bool,
    // Files tab
    search: String,
    only_type: Option<u32>,
    matches: Vec<u32>,
    matches_dirty: bool,
    // Treemap
    zoom: u32,
    map: Option<(Treemap, egui::TextureHandle)>,
    // Deleting
    /// The node to delete, and whether to skip the Recycle Bin.
    confirm: Option<(u32, bool)>,
    deleting: bool,
}

impl App {
    fn new(ctx: &egui::Context, scan_now: Option<String>) -> Self {
        let (send, receive) = channel();
        let drives = win::drives();
        let target = scan_now.clone().or(drives.first().map(|d| d.root.clone())).unwrap_or_default();
        let mut app = App {
            drives,
            target,
            elevated: win::is_elevated(),
            send,
            receive,
            scanning: None,
            data: None,
            status: "Pick a drive or folder and press Scan".into(),
            tab: Tab::Tree,
            expanded: HashSet::new(),
            rows: Vec::new(),
            rows_dirty: false,
            sort: Sort::Alloc,
            ascending: false,
            selected: NONE,
            scroll_to_selected: false,
            search: String::new(),
            only_type: None,
            matches: Vec::new(),
            matches_dirty: false,
            zoom: NONE,
            map: None,
            confirm: None,
            deleting: false,
        };
        if scan_now.is_some() {
            app.start_scan(ctx);
        }
        app
    }

    fn start_scan(&mut self, ctx: &egui::Context) {
        let progress = Arc::new(Progress::default());
        self.scanning = Some(progress.clone());
        // Free the old tree first so that rescanning does not need twice the memory.
        self.data = None;
        self.map = None;
        self.confirm = None;
        self.rows.clear();
        self.matches.clear();
        let (send, ctx, target) = (self.send.clone(), ctx.clone(), self.target.clone());
        std::thread::spawn(move || {
            let result = scan::scan(&target, false, &progress).map(|s| Box::new(Loaded::new(s)));
            let _ = send.send(Message::Scanned(result));
            ctx.request_repaint();
        });
    }

    fn handle_messages(&mut self) {
        while let Ok(m) = self.receive.try_recv() {
            match m {
                Message::Scanned(Ok(loaded)) => {
                    self.scanning = None;
                    let s = &loaded.scan;
                    self.status = format!(
                        "{} in {:.2} s{}{}",
                        s.method,
                        s.elapsed.as_secs_f64(),
                        if s.skipped > 0 {
                            format!(" · {} folders or records could not be read", thousands(s.skipped))
                        } else {
                            String::new()
                        },
                        s.note.as_ref().map(|n| format!(" · {n}")).unwrap_or_default(),
                    );
                    let root = s.tree.root;
                    self.expanded = HashSet::from([root]);
                    self.selected = root;
                    self.zoom = root;
                    self.only_type = None;
                    self.data = Some(Arc::from(loaded));
                    self.drives = win::drives();
                    self.invalidate();
                }
                Message::Scanned(Err(e)) => {
                    self.scanning = None;
                    self.status = if e.kind() == std::io::ErrorKind::Interrupted {
                        "Scan cancelled".into()
                    } else {
                        format!("Could not scan {}: {e}", self.target)
                    };
                }
                Message::Deleted { node, permanent, result } => {
                    self.deleting = false;
                    match (result, self.data.as_mut().and_then(Arc::get_mut)) {
                        (Ok(()), Some(d)) => {
                            let tree = &mut d.scan.tree;
                            let path = tree.path(node);
                            self.status = if permanent {
                                format!("Permanently deleted {path}")
                            } else {
                                format!("Moved {path} to the Recycle Bin")
                            };
                            self.selected = tree.node(node).parent;
                            tree.remove(node);
                            d.files.retain(|&f| !d.scan.tree.node(f).is_removed());
                            if d.scan.tree.node(self.zoom).is_removed() {
                                self.zoom = d.scan.tree.root;
                            }
                            self.invalidate();
                        }
                        (Ok(()), None) => self.status = "Deleted; scan again to update".into(),
                        (Err(e), _) => self.status = format!("Not deleted: {e}"),
                    }
                }
                Message::Exported(Ok(p)) => self.status = format!("Saved {p}"),
                Message::Exported(Err(e)) => self.status = format!("Could not save: {e}"),
            }
        }
    }

    fn invalidate(&mut self) {
        self.rows_dirty = true;
        self.matches_dirty = true;
        self.map = None;
    }

    fn apply(&mut self, action: Action) {
        let Some(data) = &self.data else { return };
        let tree = &data.scan.tree;
        match action {
            Action::Select(n) => self.selected = n,
            Action::Reveal(n) => {
                let mut p = tree.node(n).parent;
                while p != NONE {
                    self.expanded.insert(p);
                    p = tree.node(p).parent;
                }
                self.selected = n;
                self.tab = Tab::Tree;
                self.rows_dirty = true;
                self.scroll_to_selected = true;
            }
            Action::Toggle(n) => {
                if !self.expanded.remove(&n) {
                    self.expanded.insert(n);
                }
                self.rows_dirty = true;
            }
            Action::Zoom(n) => {
                self.zoom = n;
                self.map = None;
            }
            Action::AskDelete { node, permanent } => self.confirm = Some((node, permanent)),
        }
    }

    // ---- Panels ----

    fn toolbar(&mut self, ui: &mut Ui) {
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            let busy = self.scanning.is_some() || self.deleting;
            ui.add_enabled_ui(!busy, |ui| {
                egui::ComboBox::from_id_salt("drives")
                    .width(260.0)
                    .selected_text(self.drives.iter().find(|d| d.root == self.target).map_or(self.target.clone(), drive_text))
                    .show_ui(ui, |ui| {
                        for d in &self.drives {
                            ui.selectable_value(&mut self.target, d.root.clone(), drive_text(d));
                        }
                    });
                if ui.button("Folder…").clicked()
                    && let Some(p) = rfd::FileDialog::new().pick_folder()
                {
                    self.target = p.to_string_lossy().into_owned();
                }
                if ui.button("Scan").clicked() && !self.target.is_empty() {
                    self.start_scan(ui.ctx());
                }
            });
            if let Some(p) = &self.scanning
                && ui.button("Stop").clicked()
            {
                p.cancel.store(true, Relaxed);
            }
            if let Some(d) = self.data.clone() {
                ui.separator();
                if ui.button("Export CSV…").clicked()
                    && let Some(p) = rfd::FileDialog::new()
                        .add_filter("CSV", &["csv"])
                        .set_file_name("disk usage.csv")
                        .save_file()
                {
                    self.status = "Saving…".into();
                    let (send, ctx) = (self.send.clone(), ui.ctx().clone());
                    std::thread::spawn(move || {
                        let r = std::fs::File::create(&p).and_then(|f| d.scan.tree.write_csv(f));
                        drop(d);
                        let r = r.map(|()| p.display().to_string()).map_err(|e| e.to_string());
                        let _ = send.send(Message::Exported(r));
                        ctx.request_repaint();
                    });
                }
            }
            if !self.elevated && !busy {
                ui.separator();
                let hint = "Administrator rights let the program read the NTFS file table directly, \
                            which is much faster and includes protected folders";
                if ui.button("Restart as administrator").on_hover_text(hint).clicked() {
                    // Only whole drives can use the fast scan.
                    let drive = self.target.get(..2).unwrap_or("C:");
                    if win::relaunch_elevated(drive) {
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
            }
        });
        ui.add_space(2.0);
    }

    fn status_bar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            if let Some(d) = &self.data {
                let r = d.scan.tree.node(d.scan.tree.root);
                ui.label(format!(
                    "{} files · {} folders · {} on disk",
                    thousands(r.files as u64),
                    thousands(r.dirs as u64),
                    human(r.alloc)
                ));
                ui.separator();
            }
            ui.add(egui::Label::new(&self.status).truncate());
        });
    }

    fn progress(&self, ui: &mut Ui, p: &Progress) {
        let (done, total) = (p.done.load(Relaxed), p.total.load(Relaxed));
        ui.vertical_centered(|ui| {
            ui.add_space(ui.available_height() * 0.35);
            ui.heading(format!("Scanning {}", self.target));
            ui.add_space(8.0);
            if total > 0 {
                let f = done as f32 / total as f32;
                ui.add(egui::ProgressBar::new(f).desired_width(360.0).show_percentage());
            } else {
                ui.spinner();
            }
            ui.add_space(8.0);
            ui.label(format!(
                "{} items · {}",
                thousands(p.items.load(Relaxed)),
                human(p.bytes.load(Relaxed))
            ));
        });
        ui.ctx().request_repaint_after(Duration::from_millis(50));
    }

    fn types_panel(&mut self, ui: &mut Ui, data: &Loaded) {
        ui.add_space(4.0);
        ui.strong("File types");
        ui.weak("Click one to list its files");
        ui.add_space(4.0);
        let tree = &data.scan.tree;
        let font = FontId::proportional(13.0);
        ui.spacing_mut().item_spacing.y = 0.0;
        egui::ScrollArea::vertical().auto_shrink(false).show_rows(ui, ROW, data.types.len(), |ui, range| {
            for &t in &data.types[range] {
                let e = &tree.exts[t as usize];
                let (rect, r) = ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::click());
                let picked = self.only_type == Some(t);
                row_background(ui, rect, picked, r.hovered());
                let text = ui.visuals().text_color();
                let p = ui.painter_at(rect);
                let mid = rect.center().y;
                p.rect_filled(
                    Rect::from_center_size(pos2(rect.left() + 10.0, mid), vec2(12.0, 12.0)),
                    2,
                    data.colors[t as usize],
                );
                p.with_clip_rect(rect.with_max_x(rect.right() - 75.0)).text(
                    pos2(rect.left() + 22.0, mid),
                    Align2::LEFT_CENTER,
                    type_name(&e.name),
                    font.clone(),
                    text,
                );
                p.text(pos2(rect.right() - 6.0, mid), Align2::RIGHT_CENTER, human(e.alloc), font.clone(), text);
                let r = r.on_hover_text(format!("{} files · {} on disk", thousands(e.files), human(e.alloc)));
                if r.clicked() {
                    self.only_type = (!picked).then_some(t);
                    self.tab = Tab::Files;
                    self.matches_dirty = true;
                }
            }
        });
    }

    fn tree_tab(&mut self, ui: &mut Ui, data: &Loaded, actions: &mut Vec<Action>) {
        let tree = &data.scan.tree;
        let cols = [
            ("Of parent", 110.0, Sort::Alloc),
            ("On disk", 85.0, Sort::Alloc),
            ("Size", 85.0, Sort::Size),
            ("Files", 80.0, Sort::Files),
            ("Folders", 75.0, Sort::Folders),
            ("Modified", 125.0, Sort::Modified),
        ];
        let fixed: f32 = cols.iter().map(|c| c.1).sum();

        // Header
        let (head, _) = ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::hover());
        ui.painter().rect_filled(head, 0, ui.visuals().faint_bg_color);
        let mut x = (head.right() - fixed - 12.0).max(head.left() + 120.0);
        let name_end = x;
        let mut header = |ui: &mut Ui, rect: Rect, text: &str, sort: Sort, id: usize| {
            let r = ui.interact(rect, ui.scope_id().with(("head", id)), Sense::click());
            let color = if r.hovered() { ui.visuals().strong_text_color() } else { ui.visuals().text_color() };
            let at = pos2(rect.left() + 6.0, rect.center().y);
            let p = ui.painter_at(rect);
            let end = p.text(at, Align2::LEFT_CENTER, text, FontId::proportional(13.0), color);
            if self.sort == sort && text != "Of parent" {
                let c = pos2(end.right() + 9.0, rect.center().y);
                triangle(&p, c, if self.ascending { Dir::Up } else { Dir::Down }, color);
            }
            if r.clicked() {
                if self.sort == sort {
                    self.ascending = !self.ascending;
                } else {
                    self.sort = sort;
                    self.ascending = sort == Sort::Name;
                }
                self.rows_dirty = true;
            }
        };
        header(ui, head.with_max_x(name_end), "Name", Sort::Name, 0);
        for (i, (text, w, sort)) in cols.iter().enumerate() {
            header(ui, Rect::from_x_y_ranges(x..=x + w, head.y_range()), text, *sort, i + 1);
            x += w;
        }

        if std::mem::take(&mut self.rows_dirty) {
            self.rows = visible_rows(tree, &self.expanded, self.sort, self.ascending);
        }
        self.tree_keys(ui, tree, actions);

        let mut area = egui::ScrollArea::vertical().id_salt("tree").auto_shrink(false);
        if std::mem::take(&mut self.scroll_to_selected)
            && let Some(at) = self.rows.iter().position(|r| r.0 == self.selected)
        {
            let y = at as f32 * ROW - ui.available_height() / 2.0;
            area = area.vertical_scroll_offset(y.max(0.0));
        }
        ui.spacing_mut().item_spacing.y = 0.0;
        let font = FontId::proportional(13.0);
        area.show_rows(ui, ROW, self.rows.len(), |ui, range| {
            for &(node, depth) in &self.rows[range] {
                let n = tree.node(node);
                let (rect, r) = ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::click());
                row_background(ui, rect, self.selected == node, r.hovered());
                let p = ui.painter_at(rect);
                let text = ui.visuals().text_color();
                let mid = rect.center().y;

                let left = rect.left() + 12.0 + depth.min(40) as f32 * 16.0;
                let expandable = tree.has_children(node);
                if expandable {
                    let dir = if self.expanded.contains(&node) { Dir::Down } else { Dir::Right };
                    triangle(&p, pos2(left, mid), dir, text);
                }
                let icon = if n.is_dir() { FOLDER } else { data.colors[n.ext as usize] };
                let name = p.with_clip_rect(rect.with_max_x(name_end - 6.0));
                name.rect_filled(Rect::from_center_size(pos2(left + 16.0, mid), vec2(11.0, 11.0)), 2, icon);
                name.text(
                    pos2(left + 27.0, mid),
                    Align2::LEFT_CENTER,
                    format!("{}{}", tree.name(node), suffix(n.flags)),
                    font.clone(),
                    text,
                );

                let share = match n.parent {
                    NONE => 1.0,
                    q if tree.node(q).alloc == 0 => 0.0,
                    q => n.alloc as f32 / tree.node(q).alloc as f32,
                };
                let mut x = name_end;
                let bar = Rect::from_min_max(pos2(x + 6.0, rect.top() + 4.0), pos2(x + cols[0].1 - 8.0, rect.bottom() - 4.0));
                p.rect_filled(bar, 2, ui.visuals().extreme_bg_color);
                p.rect_filled(bar.with_max_x(bar.left() + bar.width() * share), 2, Color32::from_rgb(70, 110, 190));
                p.text(bar.center(), Align2::CENTER_CENTER, format!("{:.1} %", share * 100.0), FontId::proportional(11.5), Color32::WHITE);
                x += cols[0].1;
                let count = |c: u32| if n.is_dir() { thousands(c as u64) } else { String::new() };
                let values = [human(n.alloc), human(n.size), count(n.files), count(n.dirs), win::format_time(n.mtime)];
                for (value, col) in values.into_iter().zip(&cols[1..]) {
                    p.text(pos2(x + 6.0, mid), Align2::LEFT_CENTER, value, font.clone(), text);
                    x += col.1;
                }

                let on_arrow = r.interact_pointer_pos().is_some_and(|c| (c.x - left).abs() < 9.0);
                if r.clicked() || r.secondary_clicked() {
                    actions.push(Action::Select(node));
                }
                if expandable && (r.clicked() && on_arrow || r.double_clicked() && !on_arrow) {
                    actions.push(Action::Toggle(node));
                }
                r.context_menu(|ui| menu(ui, tree, node, false, actions));
            }
        });
    }

    fn tree_keys(&mut self, ui: &Ui, tree: &Tree, actions: &mut Vec<Action>) {
        if self.confirm.is_some() || self.selected == NONE || ui.ctx().text_edit_focused() {
            return;
        }
        let Some(at) = self.rows.iter().position(|r| r.0 == self.selected) else { return };
        let pressed = |k| ui.input(|i| i.key_pressed(k));
        let open = self.expanded.contains(&self.selected);
        let mut go = None;
        if pressed(Key::ArrowDown) {
            go = self.rows.get(at + 1).map(|r| r.0);
        } else if pressed(Key::ArrowUp) {
            go = at.checked_sub(1).map(|i| self.rows[i].0);
        } else if pressed(Key::ArrowRight) && tree.has_children(self.selected) {
            if open { go = self.rows.get(at + 1).map(|r| r.0) } else { actions.push(Action::Toggle(self.selected)) }
        } else if pressed(Key::ArrowLeft) {
            let parent = tree.node(self.selected).parent;
            if open { actions.push(Action::Toggle(self.selected)) } else if parent != NONE { go = Some(parent) }
        }
        if let Some(n) = go {
            self.selected = n;
            self.scroll_to_selected = true;
        }
    }

    fn files_tab(&mut self, ui: &mut Ui, data: &Loaded, actions: &mut Vec<Action>) {
        let tree = &data.scan.tree;
        ui.horizontal(|ui| {
            let edit = egui::TextEdit::singleline(&mut self.search).hint_text("Search file names").desired_width(260.0);
            if ui.add(edit).changed() {
                self.matches_dirty = true;
            }
            if let Some(t) = self.only_type {
                let name = type_name(&tree.exts[t as usize].name);
                if ui.button(format!("Only {name}  ×")).on_hover_text("Show all types").clicked() {
                    self.only_type = None;
                    self.matches_dirty = true;
                }
            }
            if std::mem::take(&mut self.matches_dirty) {
                self.matches = find_files(data, &self.search, self.only_type);
            }
            ui.weak(format!("{} files, largest first", thousands(self.matches.len() as u64)));
        });
        ui.spacing_mut().item_spacing.y = 0.0;
        let font = FontId::proportional(13.0);
        egui::ScrollArea::vertical().id_salt("files").auto_shrink(false).show_rows(ui, ROW, self.matches.len(), |ui, range| {
            for &node in &self.matches[range] {
                let n = tree.node(node);
                let (rect, r) = ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::click());
                row_background(ui, rect, self.selected == node, r.hovered());
                let p = ui.painter_at(rect);
                let (text, weak) = (ui.visuals().text_color(), ui.visuals().weak_text_color());
                let mid = rect.center().y;
                let date = rect.right() - 130.0;
                let split = rect.left() + (date - rect.left() - 90.0) * 0.4 + 90.0;
                p.text(pos2(rect.left() + 80.0, mid), Align2::RIGHT_CENTER, human(n.alloc), font.clone(), text);
                p.rect_filled(
                    Rect::from_center_size(pos2(rect.left() + 94.0, mid), vec2(11.0, 11.0)),
                    2,
                    data.colors[n.ext as usize],
                );
                p.with_clip_rect(rect.with_max_x(split - 8.0)).text(
                    pos2(rect.left() + 105.0, mid),
                    Align2::LEFT_CENTER,
                    format!("{}{}", tree.name(node), suffix(n.flags)),
                    font.clone(),
                    text,
                );
                p.with_clip_rect(rect.with_min_x(split).with_max_x(date - 8.0)).text(
                    pos2(split, mid),
                    Align2::LEFT_CENTER,
                    tree.path(n.parent),
                    font.clone(),
                    weak,
                );
                p.text(pos2(date, mid), Align2::LEFT_CENTER, win::format_time(n.mtime), font.clone(), text);
                if r.clicked() || r.secondary_clicked() {
                    actions.push(Action::Select(node));
                }
                if r.double_clicked() {
                    actions.push(Action::Reveal(node));
                }
                r.context_menu(|ui| menu(ui, tree, node, true, actions));
            }
        });
    }

    fn treemap(&mut self, ui: &mut Ui, data: &Loaded, actions: &mut Vec<Action>) {
        let tree = &data.scan.tree;
        if self.zoom != tree.root {
            ui.horizontal(|ui| {
                if ui.button("Zoom out").clicked() {
                    actions.push(Action::Zoom(tree.node(self.zoom).parent));
                }
                if ui.button("Whole scan").clicked() {
                    actions.push(Action::Zoom(tree.root));
                }
                ui.label(tree.path(self.zoom));
            });
        }
        let (rect, r) = ui.allocate_exact_size(ui.available_size().max(vec2(1.0, 1.0)), Sense::click());
        let scale = ui.ctx().pixels_per_point();
        let limit = ui.input(|i| i.max_texture_side);
        let (w, h) = (
            ((rect.width() * scale).round() as usize).clamp(1, limit),
            ((rect.height() * scale).round() as usize).clamp(1, limit),
        );
        if self.map.as_ref().is_none_or(|(m, _)| (m.width, m.height) != (w, h)) {
            let mut map = Treemap::render(tree, self.zoom, w, h, &data.colors);
            let image = egui::ColorImage::new([w, h], std::mem::take(&mut map.pixels));
            let texture = ui.ctx().load_texture("treemap", image, egui::TextureOptions::NEAREST);
            self.map = Some((map, texture));
        }
        let Some((map, texture)) = &self.map else { return };
        let p = ui.painter_at(rect);
        p.image(texture.id(), rect, Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)), Color32::WHITE);
        let to_screen = |a: crate::treemap::Area| {
            Rect::from_min_size(rect.min + vec2(a.x, a.y) / scale, vec2(a.w, a.h) / scale)
        };
        for t in map.tiles.iter().filter(|t| t.depth == 1) {
            let a = to_screen(t.area);
            p.rect_stroke(a, 0, Stroke::new(1.0, Color32::from_black_alpha(170)), StrokeKind::Inside);
            if a.width() > 60.0 && a.height() > 24.0 {
                let galley = p.layout_no_wrap(tree.name(t.node).to_string(), FontId::proportional(12.0), Color32::WHITE);
                let back = Rect::from_min_size(a.min + vec2(3.0, 3.0), galley.size() + vec2(8.0, 2.0));
                let clip = p.with_clip_rect(a.shrink(3.0));
                clip.rect_filled(back, 3, Color32::from_black_alpha(150));
                clip.galley(back.min + vec2(4.0, 1.0), galley, Color32::WHITE);
            }
        }
        if let Some(t) = map.tiles.iter().find(|t| t.node == self.selected && t.depth > 0) {
            let a = to_screen(t.area).expand(1.0);
            p.rect_stroke(a, 0, Stroke::new(3.0, Color32::BLACK), StrokeKind::Middle);
            p.rect_stroke(a, 0, Stroke::new(1.5, Color32::WHITE), StrokeKind::Middle);
        }

        let node_at = |pos: Pos2| {
            let v = (pos - rect.min) * scale;
            map.at(v.x.max(0.0) as usize, v.y.max(0.0) as usize)
        };
        if (r.clicked() || r.secondary_clicked())
            && let Some(node) = r.interact_pointer_pos().and_then(node_at)
        {
            actions.push(if r.clicked() { Action::Reveal(node) } else { Action::Select(node) });
        }
        if self.selected != NONE {
            r.context_menu(|ui| menu(ui, tree, self.selected, true, actions));
        }
        if !r.context_menu_opened()
            && let Some(node) = r.hover_pos().and_then(node_at)
        {
            let text = format!("{}\n{}", tree.path(node), human(tree.node(node).alloc));
            r.on_hover_text_at_pointer(text);
        }
    }

    fn confirm_delete(&mut self, ctx: &egui::Context, data: &Loaded) {
        let Some((node, permanent)) = self.confirm else { return };
        let tree = &data.scan.tree;
        let n = tree.node(node);
        let mut answer = None;
        let modal = egui::Modal::new(egui::Id::unique("confirm")).show(ctx, |ui| {
            ui.set_max_width(480.0);
            ui.heading(if permanent { "Delete permanently?" } else { "Move to the Recycle Bin?" });
            ui.add_space(6.0);
            ui.label(tree.path(node));
            ui.label(if n.is_dir() {
                format!("{} on disk, {} files", human(n.alloc), thousands(n.files as u64))
            } else {
                format!("{} on disk", human(n.alloc))
            });
            if permanent {
                ui.add_space(6.0);
                ui.colored_label(ui.visuals().error_fg_color, "This cannot be undone.");
            }
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                let yes = if permanent { "Delete permanently" } else { "Move to Recycle Bin" };
                let enter = ui.memory(|m| m.focused().is_none()) && ui.input(|i| i.key_pressed(Key::Enter));
                if ui.button(yes).clicked() || enter {
                    answer = Some(true);
                }
                if ui.button("Cancel").clicked() {
                    answer = Some(false);
                }
            });
        });
        if answer == Some(true) {
            self.deleting = true;
            self.status = if permanent { "Deleting…" } else { "Moving to the Recycle Bin…" }.into();
            let (send, ctx, path) = (self.send.clone(), ctx.clone(), tree.path(node));
            // Windows may show its own dialog, which must not block this window.
            std::thread::spawn(move || {
                let result = win::delete(&path, permanent);
                let _ = send.send(Message::Deleted { node, permanent, result });
                ctx.request_repaint();
            });
        }
        if answer.is_some() || modal.should_close() {
            self.confirm = None;
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        self.handle_messages();
        egui::Panel::top("toolbar").show(ui, |ui| self.toolbar(ui));
        egui::Panel::bottom("status").show(ui, |ui| self.status_bar(ui));

        if let Some(p) = self.scanning.clone() {
            egui::CentralPanel::default().show(ui, |ui| self.progress(ui, &p));
            return;
        }
        let Some(data) = self.data.clone() else {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.centered_and_justified(|ui| ui.weak("Pick a drive or folder above and press Scan"));
            });
            return;
        };
        let mut actions = Vec::new();
        egui::Panel::bottom("treemap")
            .resizable(true)
            .default_size(300.0)
            .size_range(80.0..=(ui.available_height() - 150.0).max(80.0))
            .show(ui, |ui| self.treemap(ui, &data, &mut actions));
        egui::Panel::right("types")
            .resizable(true)
            .default_size(210.0)
            .size_range(150.0..=400.0)
            .show(ui, |ui| self.types_panel(ui, &data));
        egui::CentralPanel::default().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.tab, Tab::Tree, "Folders");
                ui.selectable_value(&mut self.tab, Tab::Files, "Largest files");
            });
            ui.add_space(2.0);
            match self.tab {
                Tab::Tree => self.tree_tab(ui, &data, &mut actions),
                Tab::Files => self.files_tab(ui, &data, &mut actions),
            }
        });
        if self.confirm.is_none()
            && self.selected != NONE
            && self.selected != data.scan.tree.root
            && !ui.ctx().text_edit_focused()
            && let Some(permanent) = ui.input(|i| delete_key(&i.events, i.modifiers))
        {
            actions.push(Action::AskDelete { node: self.selected, permanent });
        }
        self.confirm_delete(ui.ctx(), &data);
        drop(data);
        if !actions.is_empty() {
            ui.ctx().request_repaint();
        }
        for a in actions {
            // One deletion at a time.
            if !(self.deleting && matches!(a, Action::AskDelete { .. })) {
                self.apply(a);
            }
        }
    }
}

// ---- Helpers ----

fn menu(ui: &mut Ui, tree: &Tree, node: u32, reveal: bool, actions: &mut Vec<Action>) {
    if ui.button("Show in Explorer").clicked() {
        win::show_in_explorer(&tree.path(node));
        ui.close();
    }
    if ui.button("Copy path").clicked() {
        ui.ctx().copy_text(tree.path(node));
        ui.close();
    }
    if reveal && ui.button("Show in folder list").clicked() {
        actions.push(Action::Reveal(node));
        ui.close();
    }
    let n = tree.node(node);
    let folder = if n.is_dir() { node } else { n.parent };
    if folder != NONE && ui.button("Zoom treemap to folder").clicked() {
        actions.push(Action::Zoom(folder));
        ui.close();
    }
    if node != tree.root {
        ui.separator();
        if ui.button("Move to Recycle Bin…").clicked() {
            actions.push(Action::AskDelete { node, permanent: false });
            ui.close();
        }
        if ui.button("Delete permanently…").clicked() {
            actions.push(Action::AskDelete { node, permanent: true });
            ui.close();
        }
    }
}

/// Whether Delete was pressed: `Some(true)` with Shift, which skips the Recycle Bin.
fn delete_key(events: &[egui::Event], now: egui::Modifiers) -> Option<bool> {
    events.iter().find_map(|e| match e {
        egui::Event::Key { key: Key::Delete, pressed: true, modifiers, .. } => Some(modifiers.shift),
        // On Windows egui reports Shift+Delete as Cut, just like Ctrl+X.
        egui::Event::Cut if now.shift && !now.ctrl => Some(true),
        _ => None,
    })
}

fn visible_rows(tree: &Tree, expanded: &HashSet<u32>, sort: Sort, ascending: bool) -> Vec<(u32, u32)> {
    let mut rows = Vec::new();
    let mut stack = vec![(tree.root, 0)];
    while let Some((node, depth)) = stack.pop() {
        rows.push((node, depth));
        if !expanded.contains(&node) {
            continue;
        }
        let mut kids: Vec<u32> = tree.children(node).collect();
        let n = |c: &u32| tree.node(*c);
        match sort {
            Sort::Alloc => {} // already in this order
            Sort::Name => kids.sort_by_cached_key(|&c| Reverse(tree.name(c).to_lowercase())),
            Sort::Size => kids.sort_by_key(|c| Reverse(n(c).size)),
            Sort::Files => kids.sort_by_key(|c| Reverse(n(c).files)),
            Sort::Folders => kids.sort_by_key(|c| Reverse(n(c).dirs)),
            Sort::Modified => kids.sort_by_key(|c| Reverse(n(c).mtime)),
        }
        // Kids are in descending order; the stack reverses whatever is pushed.
        if !ascending {
            kids.reverse();
        }
        stack.extend(kids.into_iter().map(|c| (c, depth + 1)));
    }
    rows
}

fn find_files(data: &Loaded, search: &str, only: Option<u32>) -> Vec<u32> {
    let tree = &data.scan.tree;
    let search = search.trim().to_lowercase();
    data.files
        .par_iter()
        .copied()
        .filter(|&f| only.is_none_or(|t| tree.node(f).ext == t))
        .filter(|&f| search.is_empty() || tree.name(f).to_lowercase().contains(&search))
        .collect()
}

fn drive_text(d: &Drive) -> String {
    format!("{} {} ({} free of {}, {})", &d.root[..2], d.label, human(d.free), human(d.total), d.fs)
}

fn type_name(ext: &str) -> String {
    if ext.is_empty() { "(no extension)".into() } else { format!(".{ext}") }
}

fn suffix(flags: u8) -> &'static str {
    if flags & HARDLINK != 0 {
        "  (hard link, counted elsewhere)"
    } else if flags & LINK != 0 {
        "  (link, not followed)"
    } else {
        ""
    }
}

fn row_background(ui: &Ui, rect: Rect, selected: bool, hovered: bool) {
    let v = ui.visuals();
    if selected {
        ui.painter().rect_filled(rect, 0, v.selection.bg_fill.gamma_multiply(0.6));
    } else if hovered {
        ui.painter().rect_filled(rect, 0, v.widgets.hovered.bg_fill.gamma_multiply(0.4));
    }
}

enum Dir {
    Up,
    Down,
    Right,
}

fn triangle(p: &egui::Painter, c: Pos2, dir: Dir, color: Color32) {
    let points = match dir {
        Dir::Up => [vec2(-4.0, 2.5), vec2(4.0, 2.5), vec2(0.0, -3.0)],
        Dir::Down => [vec2(-4.0, -2.5), vec2(4.0, -2.5), vec2(0.0, 3.0)],
        Dir::Right => [vec2(-2.5, -4.0), vec2(3.0, 0.0), vec2(-2.5, 4.0)],
    };
    p.add(Shape::convex_polygon(points.map(|v| c + v).to_vec(), color, Stroke::NONE));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{DIR, Entry, push_name};

    fn loaded() -> Loaded {
        let mut names = Vec::new();
        let items = [("", NONE, DIR, 0), ("b", 0, DIR, 0), ("A.txt", 0, 0, 5), ("c.LOG", 1, 0, 9), ("d.txt", 1, 0, 1)];
        let entries = items
            .iter()
            .map(|&(name, parent, flags, alloc)| {
                let (name_off, name_len) = push_name(&mut names, name);
                Entry { name_off, name_len, flags, parent, size: alloc, alloc, mtime: alloc }
            })
            .collect();
        let tree = Tree::build(names, entries, 0, "X:\\".into());
        Loaded::new(Scan { tree, method: "test", skipped: 0, note: None, elapsed: Duration::ZERO })
    }

    #[test]
    fn rows_follow_sorting() {
        let d = loaded();
        let ids = |expanded: &[u32], sort, asc| -> Vec<u32> {
            let e = expanded.iter().copied().collect();
            visible_rows(&d.scan.tree, &e, sort, asc).iter().map(|r| r.0).collect()
        };
        assert_eq!(ids(&[], Sort::Alloc, false), [0]);
        assert_eq!(ids(&[0, 1], Sort::Alloc, false), [0, 1, 3, 4, 2]);
        assert_eq!(ids(&[0, 1], Sort::Alloc, true), [0, 2, 1, 4, 3]);
        assert_eq!(ids(&[0], Sort::Name, true), [0, 2, 1]);
        assert_eq!(ids(&[0], Sort::Name, false), [0, 1, 2]);
    }

    #[test]
    fn delete_keys() {
        use egui::{Event, Modifiers};
        let del = |modifiers| Event::Key { key: Key::Delete, physical_key: None, pressed: true, repeat: false, modifiers };
        assert_eq!(delete_key(&[del(Modifiers::NONE)], Modifiers::NONE), Some(false));
        assert_eq!(delete_key(&[del(Modifiers::SHIFT)], Modifiers::SHIFT), Some(true));
        assert_eq!(delete_key(&[Event::Cut], Modifiers::SHIFT), Some(true));
        assert_eq!(delete_key(&[Event::Cut], Modifiers::CTRL), None, "Ctrl+X must not delete");
        assert_eq!(delete_key(&[], Modifiers::SHIFT), None);
    }

    #[test]
    fn search_and_type_filter() {
        let d = loaded();
        assert_eq!(find_files(&d, "", None), [3, 2, 4]);
        assert_eq!(find_files(&d, "LOG", None), [3]);
        let txt = d.scan.tree.exts.iter().position(|e| e.name == "txt").unwrap() as u32;
        assert_eq!(find_files(&d, "", Some(txt)), [2, 4]);
        assert_eq!(find_files(&d, "d", Some(txt)), [4]);
    }
}
