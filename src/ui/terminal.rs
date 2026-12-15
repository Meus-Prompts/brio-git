//! Terminal integrado: PTY + emulação VT do `alacritty_terminal`, renderizado no egui.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use alacritty_terminal::event::{Event, EventListener, Notify, OnResize, WindowSize};
use alacritty_terminal::event_loop::{EventLoop, EventLoopSender, Notifier};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Boundary, Column, Direction, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::search::{Match, RegexSearch};
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::tty;
use alacritty_terminal::vte::ansi::{Color, NamedColor, Rgb};
use egui::text::{LayoutJob, TextFormat};
use egui::{Color32, Key, Pos2, Rect, Sense, Ui, pos2, vec2};

use crate::theme;

/// Largura da barra de rolagem à direita do terminal.
const SCROLLBAR_W: f32 = 10.0;

#[derive(Clone)]
struct Listener {
    ctx: egui::Context,
    sender: Arc<Mutex<Option<EventLoopSender>>>,
    exited: Arc<AtomicBool>,
    title: Arc<Mutex<String>>,
}

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        match event {
            Event::Wakeup | Event::Bell | Event::CursorBlinkingChange => self.ctx.request_repaint(),
            Event::Title(t) => *self.title.lock().unwrap() = t,
            Event::ResetTitle => self.title.lock().unwrap().clear(),
            Event::PtyWrite(s) => {
                if let Some(tx) = self.sender.lock().unwrap().as_ref() {
                    Notifier(tx.clone()).notify(s.into_bytes());
                }
            }
            Event::ClipboardStore(_, text) => self.ctx.copy_text(text),
            Event::ChildExit(_) | Event::Exit => {
                self.exited.store(true, Ordering::Relaxed);
                self.ctx.request_repaint();
            }
            _ => {}
        }
    }
}

struct Size {
    cols: usize,
    lines: usize,
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.lines
    }
    fn screen_lines(&self) -> usize {
        self.lines
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

pub struct Terminal {
    term: Arc<FairMutex<Term<Listener>>>,
    notifier: Notifier,
    listener: Listener,
    size: (usize, usize),
    id: egui::Id,
    /// Fração de linha da roda do mouse ainda não aplicada (o scroll suave
    /// chega em poucos pixels por quadro).
    scroll_acc: f32,
    /// Número sequencial da aba ("Terminal 2").
    pub seq: u32,
    /// Shell da distro WSL: arquivos soltos viram caminhos Linux.
    wsl: bool,
    /// Botão do mouse pressionado que está sendo repassado ao app (mouse reporting).
    mouse_button: Option<u8>,
    /// Última célula informada ao app, para não repetir movimento na mesma célula.
    mouse_cell: Option<(usize, usize)>,
    /// Link sob o ponteiro com Ctrl pressionado (sublinhado e clicável).
    hover_link: Option<Link>,
    /// Barra de busca no histórico (Ctrl+Shift+F).
    search: Option<SearchBar>,
}

/// Trecho clicável de uma linha da grade: URL escrita na tela ou hyperlink OSC 8.
#[derive(Clone, Debug, PartialEq)]
struct Link {
    line: Line,
    /// Colunas `[start, end)`.
    start: usize,
    end: usize,
    url: String,
}

#[derive(Default)]
struct SearchBar {
    query: String,
    regex: Option<RegexSearch>,
    current: Option<Match>,
    not_found: bool,
    /// Pede foco para o campo no próximo quadro.
    focus: bool,
}

impl Terminal {
    pub fn spawn(cwd: &Path, ctx: &egui::Context, seq: u32) -> anyhow::Result<Self> {
        let listener = Listener {
            ctx: ctx.clone(),
            sender: Arc::new(Mutex::new(None)),
            exited: Arc::new(AtomicBool::new(false)),
            title: Arc::new(Mutex::new(String::new())),
        };
        let (cols, lines) = (100usize, 12usize);
        let term = Term::new(Config::default(), &Size { cols, lines }, listener.clone());
        let term = Arc::new(FairMutex::new(term));
        let env: HashMap<String, String> =
            [("TERM", "xterm-256color"), ("COLORTERM", "truecolor")].into_iter().map(|(k, v)| (k.into(), v.into())).collect();
        // Repositório do WSL aberto no Windows: o terminal é um shell da distro.
        let (shell, working_directory) = match crate::wsl::parse(cwd).filter(|_| cfg!(windows)) {
            Some(w) => (Some(tty::Shell::new("wsl.exe".into(), vec!["-d".into(), w.distro, "--cd".into(), w.linux])), None),
            None => (None, Some(cwd.to_path_buf())),
        };
        let wsl = shell.is_some();
        // No Windows `Options` tem também `escape_args`; o update cobre esse campo.
        #[allow(clippy::needless_update)]
        let opts = tty::Options { shell, working_directory, drain_on_exit: true, env, ..Default::default() };
        let ws = WindowSize { num_lines: lines as u16, num_cols: cols as u16, cell_width: 8, cell_height: 16 };
        let pty = tty::new(&opts, ws, 0)?;
        let event_loop = EventLoop::new(term.clone(), listener.clone(), pty, true, false)?;
        let sender = event_loop.channel();
        *listener.sender.lock().unwrap() = Some(sender.clone());
        event_loop.spawn();
        Ok(Self {
            term,
            notifier: Notifier(sender),
            listener,
            size: (cols, lines),
            id: egui::Id::unique(("terminal", cwd, seq)),
            scroll_acc: 0.0,
            seq,
            wsl,
            mouse_button: None,
            mouse_cell: None,
            hover_link: None,
            search: None,
        })
    }

    pub fn exited(&self) -> bool {
        self.listener.exited.load(Ordering::Relaxed)
    }

    pub fn title(&self) -> String {
        self.listener.title.lock().unwrap().clone()
    }

    /// Título da aba: o que o shell definiu (OSC 0/2) ou "Terminal N".
    pub fn tab_label(&self) -> String {
        let t = self.title();
        if t.trim().is_empty() { format!("Terminal {}", self.seq) } else { t }
    }

    pub fn focus(&self, ctx: &egui::Context) {
        ctx.memory_mut(|m| m.request_focus(self.id));
    }

    /// O terminal (ou a busca dele) tem o foco do teclado: atalhos do app não devem roubar teclas.
    pub fn has_focus(&self, ctx: &egui::Context) -> bool {
        ctx.memory(|m| m.focused().is_some_and(|f| f == self.id || f == self.id.with("search")))
    }

    /// Texto visível na tela (usado pelos testes e2e).
    #[cfg(test)]
    pub fn screen_text(&self) -> String {
        let term = self.term.lock();
        let mut out = String::new();
        let mut last_line = None;
        for cell in term.renderable_content().display_iter {
            if last_line.is_some_and(|l| l != cell.point.line) {
                out.push('\n');
            }
            last_line = Some(cell.point.line);
            out.push(cell.c);
        }
        out
    }

    /// Texto selecionado com o mouse, se houver.
    pub fn selected_text(&self) -> Option<String> {
        self.term.lock().selection_to_string().filter(|s| !s.is_empty())
    }

    /// Linhas do histórico acima da tela visível (0 = no fim).
    #[cfg(test)]
    pub fn display_offset(&self) -> usize {
        self.term.lock().grid().display_offset()
    }

    fn write(&self, bytes: impl Into<Vec<u8>>) {
        self.notifier.notify(bytes.into());
    }

    /// Entrada digitada: como num terminal de verdade, desfaz a seleção e volta ao fim do histórico.
    fn type_bytes(&self, bytes: impl Into<Vec<u8>>) {
        let mut term = self.term.lock();
        term.selection = None;
        term.scroll_display(Scroll::Bottom);
        drop(term);
        self.write(bytes);
    }

    /// Cola texto respeitando o *bracketed paste* (o app sabe que é colagem, não digitação).
    fn paste(&self, text: &str) {
        let text = sanitize_paste(text);
        if self.term.lock().mode().contains(TermMode::BRACKETED_PASTE) {
            self.type_bytes(format!("\x1b[200~{text}\x1b[201~").into_bytes());
        } else {
            self.type_bytes(text.into_bytes());
        }
    }

    /// Copia a seleção para o clipboard; `false` se não há nada selecionado.
    fn copy_selection(&self, ctx: &egui::Context) -> bool {
        match self.selected_text() {
            Some(text) => {
                ctx.copy_text(text);
                true
            }
            None => false,
        }
    }

    /// Célula da grade (contando o histórico rolado) sob `p`, e de que lado dela o ponteiro está.
    fn grid_point(&self, p: Pos2, origin: Pos2, cw: f32, ch: f32, display_offset: usize) -> (Point, Side) {
        let (cols, lines) = self.size;
        let x = ((p.x - origin.x) / cw).max(0.0);
        let col = x as usize;
        let side = if col >= cols || x.fract() >= 0.5 { Side::Right } else { Side::Left };
        let row = (((p.y - origin.y) / ch).floor().max(0.0) as usize).min(lines - 1);
        (Point::new(Line(row as i32 - display_offset as i32), Column(col.min(cols - 1))), side)
    }

    /// Seleção com o mouse: arrastar = trecho (Alt = bloco), duplo clique = palavra, triplo = linha.
    fn mouse_select(&self, ui: &Ui, resp: &egui::Response, rect: Rect, cw: f32, ch: f32) {
        let origin = rect.min + vec2(4.0, 2.0);
        let start = |ty: SelectionType, p: Pos2| {
            let mut term = self.term.lock();
            let (point, side) = self.grid_point(p, origin, cw, ch, term.grid().display_offset());
            term.selection = Some(Selection::new(ty, point, side));
        };
        let pos = resp.interact_pointer_pos();
        if resp.triple_clicked() || resp.double_clicked() {
            let ty = if resp.triple_clicked() { SelectionType::Lines } else { SelectionType::Semantic };
            if let Some(p) = pos {
                start(ty, p);
            }
        } else if resp.clicked() {
            self.term.lock().selection = None;
        } else if resp.drag_started_by(egui::PointerButton::Primary) {
            let ty = if ui.input(|i| i.modifiers.alt) { SelectionType::Block } else { SelectionType::Simple };
            if let Some(p) = ui.input(|i| i.pointer.press_origin()).or(pos) {
                start(ty, p);
            }
        } else if resp.dragged_by(egui::PointerButton::Primary)
            && let Some(p) = pos
        {
            let mut term = self.term.lock();
            // Arrastar além da borda rola o histórico, para selecionar mais que uma tela.
            if p.y < rect.top() {
                term.scroll_display(Scroll::Delta(1));
            } else if p.y > rect.bottom() {
                term.scroll_display(Scroll::Delta(-1));
            }
            let (point, side) = self.grid_point(p, origin, cw, ch, term.grid().display_offset());
            if let Some(sel) = term.selection.as_mut() {
                sel.update(point, side);
            }
            ui.ctx().request_repaint();
        }
    }

    /// Arquivos arrastados para o terminal: o caminho entra como se tivesse sido colado.
    fn handle_drop(&self, ui: &Ui, area: Rect) {
        let (hovering, dropped, pointer) = ui.input(|i| (!i.raw.hovered_files.is_empty(), i.raw.dropped_files.clone(), i.pointer.hover_pos()));
        // Durante o arraste o sistema nem sempre informa a posição do ponteiro: sem posição, vale o terminal.
        if pointer.is_some_and(|p| !area.contains(p)) {
            return;
        }
        if hovering {
            let painter = ui.painter_at(area);
            painter.rect_filled(area, 0.0, theme::p().primary.gamma_multiply(0.08));
            painter.rect_stroke(area.shrink(1.0), 4.0, egui::Stroke::new(2.0, theme::p().primary), egui::StrokeKind::Inside);
            painter.text(area.center(), egui::Align2::CENTER_CENTER, "Solte para inserir o caminho", egui::FontId::proportional(14.0), theme::p().text_bright);
        }
        // Nome com caractere de controle (ex.: ^U + comando + Enter) poderia reescrever a linha do shell.
        let paths: Vec<_> = dropped
            .iter()
            .map(|f| f.path().to_path_buf())
            .filter(|p| !p.as_os_str().is_empty() && !p.to_string_lossy().chars().any(char::is_control))
            .collect();
        if !paths.is_empty() {
            self.paste(&dropped_paths_text(&paths, self.wsl));
            self.focus(ui.ctx());
        }
    }

    pub fn show(&mut self, ui: &mut Ui) {
        let font = theme::mono(13.0);
        let (cw, ch) = ui.ctx().fonts_mut(|f| (f.glyph_width(&font, 'M'), f.row_height(&font)));
        let full = ui.available_rect_before_wrap();
        ui.allocate_rect(full, Sense::hover());
        let (rect, bar) = full.split_left_right_at_x(full.right() - SCROLLBAR_W);
        let resp = ui.interact(rect, self.id, Sense::click_and_drag());
        if resp.clicked() || resp.drag_started() {
            resp.request_focus();
        }

        let cols = ((rect.width() - 8.0) / cw).floor().max(2.0) as usize;
        let lines = ((rect.height() - 4.0) / ch).floor().max(1.0) as usize;
        if (cols, lines) != self.size {
            self.size = (cols, lines);
            self.term.lock().resize(Size { cols, lines });
            self.notifier.on_resize(WindowSize { num_lines: lines as u16, num_cols: cols as u16, cell_width: cw as u16, cell_height: ch as u16 });
        }

        let origin = rect.min + vec2(4.0, 2.0);
        self.update_hover_link(ui, &resp, origin, cw, ch);
        let reporting = self.hover_link.is_none() && self.mouse_report(ui, &resp, origin, cw, ch);
        if !reporting {
            self.mouse_select(ui, &resp, rect, cw, ch);
        }
        let menu = |ui: &mut Ui| {
            let has_selection = self.selected_text().is_some();
            if ui.add_enabled(has_selection, egui::Button::new("Copiar").shortcut_text("Ctrl+Shift+C")).clicked() {
                self.copy_selection(ui.ctx());
                ui.close();
            }
            if ui.add(egui::Button::new("Colar").shortcut_text("Ctrl+Shift+V")).clicked() {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::RequestPaste);
                self.focus(ui.ctx());
                ui.close();
            }
            ui.separator();
            if ui.add(egui::Button::new("Buscar").shortcut_text("Ctrl+Shift+F")).clicked() {
                self.open_search();
                ui.close();
            }
        };
        // Com mouse reporting o botão direito é do app; Shift+clique abre o menu.
        if !reporting {
            resp.context_menu(menu);
        }

        let focused = resp.has_focus();
        if focused {
            ui.memory_mut(|m| {
                m.set_focus_lock_filter(self.id, egui::EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: true })
            });
            self.handle_input(ui);
        }
        if resp.hovered() {
            self.scroll_acc += ui.input(|i| i.smooth_scroll_delta.y) / ch;
            let lines = self.scroll_acc.trunc() as i32;
            if lines != 0 {
                self.scroll_acc -= lines as f32;
                let pointer = ui.input(|i| i.pointer.hover_pos()).unwrap_or(rect.min);
                let cell = ((pointer.x - rect.left() - 4.0) / cw, (pointer.y - rect.top() - 2.0) / ch);
                self.wheel(lines, (cell.0.max(0.0) as usize, cell.1.max(0.0) as usize));
            }
        } else {
            self.scroll_acc = 0.0;
        }

        self.paint(ui, rect.shrink2(vec2(4.0, 2.0)), cw, ch, focused);
        self.scrollbar(ui, bar);
        self.search_bar(ui, rect);
        self.handle_drop(ui, full);
    }

    /// Ctrl sobre uma URL (ou hyperlink OSC 8) a sublinha; Ctrl+clique abre no navegador.
    fn update_hover_link(&mut self, ui: &Ui, resp: &egui::Response, origin: Pos2, cw: f32, ch: f32) {
        let (ctrl, pointer) = ui.input(|i| (i.modifiers.command, i.pointer.hover_pos()));
        self.hover_link = match pointer.filter(|_| ctrl && resp.contains_pointer()) {
            Some(p) => {
                let offset = self.term.lock().grid().display_offset();
                let (point, _) = self.grid_point(p, origin, cw, ch, offset);
                self.link_at(point)
            }
            None => None,
        };
        if let Some(link) = &self.hover_link {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            // O destino real: num hyperlink OSC 8 o texto visível pode ser outro.
            resp.clone().on_hover_text(format!("Ctrl+clique para abrir {}", link.url));
            if resp.clicked() {
                crate::ui::open_path(std::ffi::OsStr::new(&link.url));
            }
        }
    }

    fn link_at(&self, point: Point) -> Option<Link> {
        let term = self.term.lock();
        let row = &term.grid()[point.line];
        let cols = self.size.0.min(row.len());
        let uri_at = |c: usize| row[Column(c)].hyperlink().map(|h| h.uri().to_string());
        // Só links web: qualquer programa pode imprimir um OSC 8, e `file:`/outros esquemas
        // passados ao abridor do sistema poderiam executar algo.
        if let Some(url) = uri_at(point.column.0).filter(|u| is_web_url(u)) {
            let same = |c: &usize| uri_at(*c).as_deref() == Some(url.as_str());
            let start = (0..point.column.0).rev().take_while(same).last().unwrap_or(point.column.0);
            let end = (point.column.0..cols).take_while(same).last().unwrap_or(point.column.0) + 1;
            return Some(Link { line: point.line, start, end, url });
        }
        let chars: Vec<char> = (0..cols).map(|c| row[Column(c)].c).collect();
        find_urls(&chars).into_iter().find(|(s, e, _)| (*s..*e).contains(&point.column.0)).map(|(start, end, url)| Link { line: point.line, start, end, url })
    }

    /// Repassa cliques e movimento ao app (vim, htop, lazygit) quando ele liga o mouse.
    /// Shift mantém a seleção local, como nos terminais nativos. `true` = o app ficou com o mouse.
    fn mouse_report(&mut self, ui: &Ui, resp: &egui::Response, origin: Pos2, cw: f32, ch: f32) -> bool {
        let mode = *self.term.lock().mode();
        if !mode.intersects(TermMode::MOUSE_MODE) || ui.input(|i| i.modifiers.shift) {
            self.mouse_button = None;
            return false;
        }
        let (cols, lines) = self.size;
        let cell = |p: Pos2| {
            let col = ((p.x - origin.x) / cw).floor().clamp(0.0, (cols - 1) as f32) as usize;
            let row = ((p.y - origin.y) / ch).floor().clamp(0.0, (lines - 1) as f32) as usize;
            (col, row)
        };
        let mods = |m: egui::Modifiers| if m.alt { 8 } else { 0 } + if m.ctrl { 16 } else { 0 };
        for ev in ui.input(|i| i.events.clone()) {
            match ev {
                egui::Event::PointerButton { pos, button, pressed, modifiers } => {
                    let code = match button {
                        egui::PointerButton::Primary => 0,
                        egui::PointerButton::Middle => 1,
                        egui::PointerButton::Secondary => 2,
                        _ => continue,
                    };
                    // Aperta dentro do terminal; solta o botão que foi apertado aqui.
                    if (pressed && !resp.contains_pointer()) || (!pressed && self.mouse_button != Some(code)) {
                        continue;
                    }
                    self.mouse_button = pressed.then_some(code);
                    let c = cell(pos);
                    self.mouse_cell = Some(c);
                    self.send_mouse(mode, code + mods(modifiers), c, pressed);
                }
                egui::Event::PointerMoved(pos) => {
                    let c = cell(pos);
                    if self.mouse_cell == Some(c) {
                        continue;
                    }
                    let base = match self.mouse_button {
                        Some(b) if mode.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION) => b,
                        None if mode.contains(TermMode::MOUSE_MOTION) && resp.contains_pointer() => 3,
                        _ => continue,
                    };
                    self.mouse_cell = Some(c);
                    let m = ui.input(|i| i.modifiers);
                    self.send_mouse(mode, base + 32 + mods(m), c, true);
                }
                _ => {}
            }
        }
        true
    }

    /// Relatório de mouse no formato que o app pediu: SGR (`ESC[<b;x;yM`) ou X10 (`ESC[M` + bytes).
    fn send_mouse(&self, mode: TermMode, button: u8, (col, row): (usize, usize), pressed: bool) {
        let (col, row) = (col + 1, row + 1);
        if mode.contains(TermMode::SGR_MOUSE) {
            self.write(format!("\x1b[<{button};{col};{row}{}", if pressed { 'M' } else { 'm' }).into_bytes());
        } else {
            // No X10 a soltura não diz o botão (é o 3); só cabe até a coluna/linha 223.
            let b = if pressed { button } else { 3 + (button & !3) };
            self.write(vec![0x1b, b'[', b'M', 32 + b, 32 + col.min(223) as u8, 32 + row.min(223) as u8]);
        }
    }

    fn open_search(&mut self) {
        // Seleção de uma linha vira o termo buscado, como no VS Code.
        let query = self.selected_text().filter(|t| !t.contains('\n')).unwrap_or_default();
        let mut bar = SearchBar { focus: true, ..Default::default() };
        bar.query = query;
        self.search = Some(bar);
        if self.search.as_ref().is_some_and(|b| !b.query.is_empty()) {
            self.search_from_bottom();
        }
    }

    /// Recomeça a busca da última linha para cima (o resultado mais recente primeiro).
    fn search_from_bottom(&mut self) {
        let Some(bar) = self.search.as_mut() else { return };
        bar.regex = if bar.query.is_empty() { None } else { RegexSearch::new(&regex_escape(&bar.query)).ok() };
        bar.current = None;
        let origin = Point::new(Line(self.size.1 as i32 - 1), Column(self.size.0 - 1));
        self.search_step(origin, Direction::Left);
    }

    /// Próximo resultado acima (`older`) ou abaixo do atual.
    fn search_next(&mut self, older: bool) {
        let Some(current) = self.search.as_ref().and_then(|b| b.current.clone()) else {
            return self.search_from_bottom();
        };
        let term = self.term.lock();
        let origin = if older { current.start().sub(&*term, Boundary::None, 1) } else { current.end().add(&*term, Boundary::None, 1) };
        drop(term);
        self.search_step(origin, if older { Direction::Left } else { Direction::Right });
    }

    fn search_step(&mut self, origin: Point, direction: Direction) {
        let Some(bar) = self.search.as_mut() else { return };
        let mut term = self.term.lock();
        let found = bar.regex.as_mut().and_then(|re| term.search_next(re, origin, direction, Side::Left, None));
        bar.not_found = found.is_none() && !bar.query.is_empty();
        // O resultado vira a seleção: fica destacado e Ctrl+Shift+C já o copia.
        term.selection = found.as_ref().map(|m| {
            let mut sel = Selection::new(SelectionType::Simple, *m.start(), Side::Left);
            sel.update(*m.end(), Side::Right);
            sel
        });
        if let Some(m) = &found {
            term.scroll_to_point(*m.start());
        }
        bar.current = found;
    }

    /// Campo de busca no canto superior direito: Enter = acima, Shift+Enter = abaixo, Esc fecha.
    fn search_bar(&mut self, ui: &mut Ui, rect: Rect) {
        let Some(bar) = self.search.as_mut() else { return };
        let area = Rect::from_min_size(pos2(rect.right() - 330.0, rect.top() + 6.0), vec2(320.0, 30.0)).intersect(rect);
        ui.painter().rect(area, 4.0, theme::p().panel_bg1, egui::Stroke::new(1.0, theme::p().text_disabled), egui::StrokeKind::Inside);
        let id = self.id.with("search");
        let (mut changed, mut step, mut close) = (false, None, false);
        ui.scope_builder(egui::UiBuilder::new().max_rect(area.shrink2(vec2(6.0, 3.0))), |ui| {
            ui.horizontal_centered(|ui| {
                let field = egui::TextEdit::singleline(&mut bar.query).id(id).hint_text("Buscar no terminal").desired_width(170.0);
                let r = ui.add(field);
                if bar.focus {
                    r.request_focus();
                    bar.focus = false;
                }
                changed = r.changed();
                let (enter, shift, esc) = ui.input(|i| (i.key_pressed(Key::Enter), i.modifiers.shift, i.key_pressed(Key::Escape)));
                if r.lost_focus() && enter {
                    step = Some(!shift);
                    bar.focus = true;
                }
                close |= esc && (r.has_focus() || r.lost_focus());
                let status = if bar.not_found { "sem resultados" } else { "" };
                ui.label(egui::RichText::new(status).size(11.0).color(theme::p().danger));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    close |= ui.small_button("✕").on_hover_text("Fechar (Esc)").clicked();
                    if ui.small_button("↓").on_hover_text("Próximo abaixo (Shift+Enter)").clicked() {
                        step = Some(false);
                    }
                    if ui.small_button("↑").on_hover_text("Próximo acima (Enter)").clicked() {
                        step = Some(true);
                    }
                });
            });
        });
        if close {
            self.search = None;
            let mut term = self.term.lock();
            term.selection = None;
            term.scroll_display(Scroll::Bottom);
            drop(term);
            self.focus(ui.ctx());
        } else if changed {
            self.search_from_bottom();
        } else if let Some(older) = step {
            self.search_next(older);
        }
    }

    /// Roda do mouse (`lines` > 0 = para cima). Como num terminal de verdade:
    /// app com mouse reporting recebe os cliques 64/65; app em tela alternativa
    /// (que não tem histórico) recebe setas; senão rola o histórico.
    fn wheel(&self, lines: i32, (col, row): (usize, usize)) {
        let mut term = self.term.lock();
        let mode = *term.mode();
        if mode.intersects(TermMode::MOUSE_MODE) {
            drop(term);
            let button = if lines > 0 { 64 } else { 65 };
            let cell = (col.min(self.size.0 - 1), row.min(self.size.1 - 1));
            for _ in 0..lines.unsigned_abs() {
                self.send_mouse(mode, button, cell, true);
            }
        } else if mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
            drop(term);
            let dir = if lines > 0 { b'A' } else { b'B' };
            let arrow = if mode.contains(TermMode::APP_CURSOR) { [0x1b, b'O', dir] } else { [0x1b, b'[', dir] };
            self.write(arrow.repeat(lines.unsigned_abs() as usize));
        } else {
            term.scroll_display(Scroll::Delta(lines));
        }
    }

    /// Barra vertical do histórico (scrollback): clicar ou arrastar posiciona a tela.
    fn scrollbar(&self, ui: &Ui, bar: Rect) {
        ui.painter().rect_filled(bar, 0.0, theme::p().app_bg);
        let mut term = self.term.lock();
        let history = term.grid().history_size();
        if history == 0 {
            return;
        }
        let offset = term.grid().display_offset();
        let track = bar.shrink(2.0);
        let total = (history + self.size.1) as f32;
        let thumb_h = (track.height() * self.size.1 as f32 / total).clamp(20.0_f32.min(track.height()), track.height());
        let free = (track.height() - thumb_h).max(1.0);

        let resp = ui.interact(bar, self.id.with("scrollbar"), Sense::click_and_drag());
        if let Some(p) = resp.interact_pointer_pos().filter(|_| resp.clicked() || resp.dragged()) {
            let frac = ((p.y - track.top() - thumb_h / 2.0) / free).clamp(0.0, 1.0);
            let target = ((1.0 - frac) * history as f32).round() as i32;
            term.scroll_display(Scroll::Delta(target - offset as i32));
        }

        let offset = term.grid().display_offset();
        let top = track.top() + free * (1.0 - offset as f32 / history as f32);
        let thumb = Rect::from_min_size(pos2(track.left(), top), vec2(track.width(), thumb_h));
        let color = if resp.dragged() || resp.hovered() { theme::p().text_secondary } else { theme::p().text_disabled };
        ui.painter().rect_filled(thumb, track.width() / 2.0, color);
    }

    fn handle_input(&mut self, ui: &Ui) {
        let app_cursor = self.term.lock().mode().contains(TermMode::APP_CURSOR);
        let events = ui.input(|i| i.events.clone());
        // Alt+letra já foi enviada como ESC+letra; o Text da mesma tecla é descartado.
        let mut skip_text = false;
        for ev in events {
            match ev {
                egui::Event::Text(_) if skip_text => skip_text = false,
                egui::Event::Text(t) => self.type_bytes(t.into_bytes()),
                egui::Event::Paste(t) => self.paste(&t),
                // Clipboard só com imagem: o egui-winit consome o Ctrl+V e não gera Key.
                // Repassa o ^V cru para o app (ex.: Claude Code) ler a imagem do clipboard.
                egui::Event::PasteImage(_) => self.type_bytes([0x16]),
                // Ctrl+C com texto selecionado copia (como no Windows Terminal); sem seleção é o ^C de sempre.
                egui::Event::Copy => {
                    if self.copy_selection(ui.ctx()) {
                        self.term.lock().selection = None;
                    } else {
                        self.type_bytes([0x03]);
                    }
                }
                egui::Event::Cut => self.type_bytes([0x18]),
                // Atalhos de terminal do Linux: Ctrl+Shift+C copia e Ctrl+Shift+V cola.
                egui::Event::Key { key: Key::C, pressed: true, modifiers, .. } if modifiers.ctrl && modifiers.shift => {
                    self.copy_selection(ui.ctx());
                }
                egui::Event::Key { key: Key::V, pressed: true, modifiers, .. } if modifiers.ctrl && modifiers.shift => {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::RequestPaste);
                }
                egui::Event::Key { key: Key::F, pressed: true, modifiers, .. } if modifiers.command && modifiers.shift => self.open_search(),
                // Alt+letra/dígito = ESC + tecla (Alt+B/Alt+F andam por palavra no shell).
                // Fica de fora no macOS, onde Option compõe caracteres.
                egui::Event::Key { key, pressed: true, modifiers, .. }
                    if modifiers.alt && !modifiers.ctrl && !cfg!(target_os = "macos") && alt_char(key, modifiers.shift).is_some() =>
                {
                    let c = alt_char(key, modifiers.shift).unwrap_or_default();
                    self.type_bytes(vec![0x1b, c]);
                    skip_text = true;
                }
                egui::Event::Key { key, pressed: true, modifiers, .. } => {
                    if let Some(bytes) = key_bytes(key, modifiers, app_cursor) {
                        self.type_bytes(bytes);
                    }
                }
                _ => {}
            }
        }
    }

    fn paint(&self, ui: &Ui, rect: Rect, cw: f32, ch: f32, focused: bool) {
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect.expand2(vec2(4.0, 2.0)), 0.0, theme::p().app_bg);
        let term = self.term.lock();
        let content = term.renderable_content();
        let colors = content.colors;
        let offset = content.display_offset as i32;
        let cursor = content.cursor.point;
        let selection = content.selection;
        let selection_bg = theme::p().app_bg.lerp_to_gamma(theme::p().primary, 0.45);

        let mut rows: Vec<Vec<(char, Color32, Color32, Flags)>> = vec![Vec::new(); self.size.1];
        for cell in content.display_iter {
            let line = cell.point.line.0 + offset;
            if line < 0 || line as usize >= rows.len() {
                continue;
            }
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            let mut fg = resolve(cell.fg, colors, true);
            let mut bg = resolve(cell.bg, colors, false);
            if cell.flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut fg, &mut bg);
            }
            if cell.flags.contains(Flags::DIM) {
                fg = fg.gamma_multiply(0.6);
            }
            if selection.is_some_and(|s| s.contains(cell.point)) {
                bg = selection_bg;
            }
            if cell.flags.contains(Flags::HIDDEN) {
                fg = bg;
            }
            rows[line as usize].push((cell.c, fg, bg, cell.flags));
        }

        let font = theme::mono(13.0);
        for (li, row) in rows.iter().enumerate() {
            let y = rect.top() + li as f32 * ch;
            // Fundos em blocos contíguos da mesma cor.
            let mut col = 0usize;
            let mut i = 0;
            while i < row.len() {
                let bg = row[i].2;
                let start = col;
                while i < row.len() && row[i].2 == bg {
                    col += if row[i].3.contains(Flags::WIDE_CHAR) { 2 } else { 1 };
                    i += 1;
                }
                if bg != theme::p().app_bg {
                    painter.rect_filled(Rect::from_min_size(pos2(rect.left() + start as f32 * cw, y), vec2((col - start) as f32 * cw, ch)), 0.0, bg);
                }
            }
            // Trechos com a mesma cor e o mesmo estilo viram uma seção do LayoutJob.
            let style = Flags::ITALIC | Flags::ALL_UNDERLINES | Flags::STRIKEOUT;
            let format = |fg: Color32, flags: Flags| {
                let line = |on: bool| if on { egui::Stroke::new(1.0, fg) } else { egui::Stroke::NONE };
                TextFormat {
                    italics: flags.contains(Flags::ITALIC),
                    underline: line(flags.intersects(Flags::ALL_UNDERLINES)),
                    strikethrough: line(flags.contains(Flags::STRIKEOUT)),
                    ..TextFormat::simple(font.clone(), fg)
                }
            };
            let layout = |visible: &dyn Fn(Flags) -> bool| {
                let mut job = LayoutJob::default();
                let mut run = String::new();
                let mut run_fmt: Option<(Color32, Flags)> = None;
                for (c, fg, _, flags) in row {
                    let fmt = (if visible(*flags) { *fg } else { Color32::TRANSPARENT }, *flags & style);
                    if run_fmt != Some(fmt) && !run.is_empty() {
                        let (f, fl) = run_fmt.unwrap();
                        job.append(&run, 0.0, format(f, fl));
                        run.clear();
                    }
                    run_fmt = Some(fmt);
                    run.push(if *c == '\0' { ' ' } else { *c });
                }
                if let Some((f, fl)) = run_fmt {
                    job.append(&run, 0.0, format(f, fl));
                }
                ui.ctx().fonts_mut(|f| f.layout_job(job))
            };
            painter.galley(pos2(rect.left(), y), layout(&|_| true), theme::p().text);
            // Negrito: a fonte mono não tem variante bold; repinta os glifos deslocados meio pixel.
            if row.iter().any(|r| r.3.contains(Flags::BOLD)) {
                let bold = layout(&|f: Flags| f.contains(Flags::BOLD));
                painter.galley(pos2(rect.left() + 0.6, y), bold, theme::p().text);
            }
        }

        if let Some(link) = &self.hover_link {
            let row = link.line.0 + offset;
            if row >= 0 && (row as usize) < self.size.1 {
                let y = rect.top() + (row + 1) as f32 * ch - 1.5;
                let (x0, x1) = (rect.left() + link.start as f32 * cw, rect.left() + link.end as f32 * cw);
                painter.line_segment([pos2(x0, y), pos2(x1, y)], egui::Stroke::new(1.0, theme::p().link));
            }
        }

        let cl = cursor.line.0 + offset;
        if cl >= 0 && (cl as usize) < self.size.1 {
            let r = Rect::from_min_size(pos2(rect.left() + cursor.column.0 as f32 * cw, rect.top() + cl as f32 * ch), vec2(cw, ch));
            if focused {
                painter.rect_filled(r, 0.0, theme::p().text.gamma_multiply(0.7));
            } else {
                painter.rect_stroke(r, 0.0, egui::Stroke::new(1.0, theme::p().text_secondary), egui::StrokeKind::Inside);
            }
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.notifier.0.send(alacritty_terminal::event_loop::Msg::Shutdown);
    }
}

/// Caminhos soltos no terminal, já escapados para o shell e separados por espaço
/// (com um espaço no fim, para continuar digitando), como fazem os terminais nativos.
fn dropped_paths_text(paths: &[std::path::PathBuf], wsl: bool) -> String {
    let quote = |p: &Path| {
        if wsl {
            shell_quote(&crate::wsl::to_linux(p))
        } else if cfg!(windows) {
            powershell_quote(&p.to_string_lossy())
        } else {
            shell_quote(&p.to_string_lossy())
        }
    };
    let mut out = paths.iter().map(|p| quote(p)).collect::<Vec<_>>().join(" ");
    out.push(' ');
    out
}

/// Texto colado sem caracteres de controle (exceto Tab e Enter), como o VTE faz: ESC poderia
/// fechar o bracketed paste e ^C/^U/^W reescreveriam a linha do shell. Quebras viram `\r`.
fn sanitize_paste(text: &str) -> String {
    text.replace("\r\n", "\r").replace('\n', "\r").chars().filter(|&c| !c.is_control() || c == '\t' || c == '\r').collect()
}

/// Aspas simples do PowerShell (shell padrão no Windows) só quando preciso: dentro delas nada
/// expande; `'` e as aspas tipográficas que o PowerShell trata como iguais são dobradas.
fn powershell_quote(s: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "\\/:._-".contains(c);
    if !s.is_empty() && s.chars().all(safe) {
        return s.to_string();
    }
    let mut out = String::from("'");
    for c in s.chars() {
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            out.push(c);
        }
        out.push(c);
    }
    out.push('\'');
    out
}

/// Aspas simples só quando preciso, lidas igual por shells POSIX e pelo fish.
fn shell_quote(s: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "/._-+:,@%=~".contains(c);
    if !s.is_empty() && s.chars().all(safe) {
        return s.to_string();
    }
    // `'` e `\` ficam FORA das aspas (`'\''`, `'\\'`): o fish interpreta `\'` e `\\` mesmo
    // dentro de aspas simples; assim bash, zsh e fish leem o mesmo caminho.
    let mut out = String::from("'");
    for c in s.chars() {
        match c {
            '\'' => out.push_str(r"'\''"),
            '\\' => out.push_str(r"'\\'"),
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

/// Bytes de uma tecla especial no padrão do xterm. Com Shift/Alt/Ctrl, setas, Home/End,
/// PgUp/PgDn e F1–F12 levam o parâmetro de modificador (`ESC[1;5A` = Ctrl+↑).
fn key_bytes(key: Key, m: egui::Modifiers, app_cursor: bool) -> Option<Vec<u8>> {
    let modifier = 1 + u8::from(m.shift) + 2 * u8::from(m.alt) + 4 * u8::from(m.ctrl);
    let plain = modifier == 1;
    // Setas, Home/End: `ESC[A` (ou `ESC O A` no modo cursor de aplicação).
    let cursor = |c: char| {
        if !plain {
            format!("\x1b[1;{modifier}{c}").into_bytes()
        } else if app_cursor {
            format!("\x1bO{c}").into_bytes()
        } else {
            format!("\x1b[{c}").into_bytes()
        }
    };
    // F1–F4: `ESC O P`; com modificador, `ESC[1;2P`.
    let ss3 = |c: char| if plain { format!("\x1bO{c}") } else { format!("\x1b[1;{modifier}{c}") }.into_bytes();
    // PgUp, Delete, F5+...: `ESC[5~`; com modificador, `ESC[5;5~`.
    let tilde = |n: u8| if plain { format!("\x1b[{n}~") } else { format!("\x1b[{n};{modifier}~") }.into_bytes();
    if m.ctrl && !m.alt {
        let name = key.name();
        if name.len() == 1 {
            let c = name.as_bytes()[0].to_ascii_lowercase();
            if c.is_ascii_lowercase() {
                return Some(vec![c - b'a' + 1]);
            }
        }
        match key {
            Key::OpenBracket => return Some(vec![0x1b]),
            Key::Backslash => return Some(vec![0x1c]),
            Key::CloseBracket => return Some(vec![0x1d]),
            Key::Space => return Some(vec![0x00]),
            _ => {}
        }
    }
    match key {
        Key::Enter => Some(if m.alt { b"\x1b\r".to_vec() } else { b"\r".to_vec() }),
        // Ctrl+Backspace apaga a palavra (^W), como no VS Code e no Windows Terminal.
        Key::Backspace => Some(if m.ctrl { vec![0x17] } else if m.alt { vec![0x1b, 0x7f] } else { vec![0x7f] }),
        Key::Tab => Some(if m.shift { b"\x1b[Z".to_vec() } else { vec![b'\t'] }),
        Key::Escape => Some(vec![0x1b]),
        Key::ArrowUp => Some(cursor('A')),
        Key::ArrowDown => Some(cursor('B')),
        Key::ArrowRight => Some(cursor('C')),
        Key::ArrowLeft => Some(cursor('D')),
        Key::Home => Some(cursor('H')),
        Key::End => Some(cursor('F')),
        Key::Insert => Some(tilde(2)),
        Key::Delete => Some(tilde(3)),
        Key::PageUp => Some(tilde(5)),
        Key::PageDown => Some(tilde(6)),
        Key::F1 => Some(ss3('P')),
        Key::F2 => Some(ss3('Q')),
        Key::F3 => Some(ss3('R')),
        Key::F4 => Some(ss3('S')),
        Key::F5 => Some(tilde(15)),
        Key::F6 => Some(tilde(17)),
        Key::F7 => Some(tilde(18)),
        Key::F8 => Some(tilde(19)),
        Key::F9 => Some(tilde(20)),
        Key::F10 => Some(tilde(21)),
        Key::F11 => Some(tilde(23)),
        Key::F12 => Some(tilde(24)),
        _ => None,
    }
}

/// Caractere de Alt+tecla (letra ou dígito), respeitando Shift para maiúsculas.
fn alt_char(key: Key, shift: bool) -> Option<u8> {
    let name = key.name();
    let c = *name.as_bytes().first().filter(|_| name.len() == 1)?;
    match c {
        b'A'..=b'Z' | b'a'..=b'z' => Some(if shift { c.to_ascii_uppercase() } else { c.to_ascii_lowercase() }),
        b'0'..=b'9' if !shift => Some(c),
        _ => None,
    }
}

/// URLs escritas numa linha (um `char` por coluna): `(início, fim exclusivo, url)`.
fn find_urls(chars: &[char]) -> Vec<(usize, usize, String)> {
    const SCHEMES: [&str; 2] = ["https://", "http://"];
    let ends = |c: char| c.is_whitespace() || c == '\0' || "\"'<>`|{}".contains(c);
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let Some(scheme) = SCHEMES.iter().find(|s| chars[i..].iter().take(s.len()).copied().eq(s.chars())) else {
            i += 1;
            continue;
        };
        let mut j = i + scheme.len();
        while j < chars.len() && !ends(chars[j]) {
            j += 1;
        }
        // Pontuação colada no fim ("veja https://x.com.") e parêntese que não abriu dentro da URL.
        loop {
            let url = &chars[i..j];
            let opens = url.iter().filter(|&&c| c == '(').count();
            let closes = url.iter().filter(|&&c| c == ')').count();
            match url.last() {
                Some('.' | ',' | ';' | ':' | '!' | '?' | ']') => j -= 1,
                Some(')') if closes > opens => j -= 1,
                _ => break,
            }
        }
        if j > i + scheme.len() {
            out.push((i, j, chars[i..j].iter().collect()));
        }
        i = j.max(i + 1);
    }
    out
}

/// `http://` ou `https://` (sem diferenciar maiúsculas), os únicos esquemas que o terminal abre.
fn is_web_url(url: &str) -> bool {
    let lower = url.get(..8).unwrap_or(url).to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://")
}

/// Busca literal: escapa os metacaracteres da regex do alacritty.
fn regex_escape(s: &str) -> String {
    s.chars().fold(String::new(), |mut out, c| {
        if r"\.+*?()|[]{}^$".contains(c) {
            out.push('\\');
        }
        out.push(c);
        out
    })
}

fn indexed(i: u8) -> Color32 {
    match i {
        0..=15 => crate::theme::p().ansi[i as usize],
        16..=231 => {
            let i = i - 16;
            let v = |x: u8| if x == 0 { 0 } else { 55 + x * 40 };
            Color32::from_rgb(v(i / 36), v((i / 6) % 6), v(i % 6))
        }
        _ => {
            let g = 8 + (i - 232) * 10;
            Color32::from_rgb(g, g, g)
        }
    }
}

fn resolve(c: Color, colors: &alacritty_terminal::term::color::Colors, fg: bool) -> Color32 {
    let rgb = |r: Rgb| Color32::from_rgb(r.r, r.g, r.b);
    match c {
        Color::Spec(r) => rgb(r),
        Color::Indexed(i) => colors[i as usize].map(rgb).unwrap_or_else(|| indexed(i)),
        Color::Named(n) => {
            if let Some(r) = colors[n] {
                return rgb(r);
            }
            match n {
                NamedColor::Foreground | NamedColor::BrightForeground => theme::p().text_bright.gamma_multiply(0.9),
                NamedColor::Background => theme::p().app_bg,
                NamedColor::Cursor => theme::p().text,
                NamedColor::DimForeground => theme::p().text_secondary,
                n => {
                    let idx = n as usize;
                    if idx < 16 { theme::p().ansi[idx] } else if fg { theme::p().text } else { theme::p().app_bg }
                }
            }
        }
    }
}

/// Abre o terminal do sistema na pasta `dir` (repositório do WSL: um shell da distro).
/// Programas sempre por caminho absoluto (ver [`crate::launch`]).
pub fn open_system_terminal(dir: &Path) -> Result<(), String> {
    use std::ffi::OsString;
    #[cfg(target_os = "macos")]
    {
        let args: Vec<OsString> = vec!["-a".into(), "Terminal".into(), dir.into()];
        crate::launch::spawn(Path::new("/usr/bin/open"), &args, None).map_err(|e| format!("Não foi possível abrir o Terminal: {e}"))
    }
    #[cfg(windows)]
    {
        // O wt.exe nasce na home, não no repositório: o Windows procura executáveis na pasta
        // atual. A pasta vai como argumento, com `;` (separador de comandos do wt) escapado.
        let wt = crate::launch::find_in_path("wt.exe");
        let wsl = crate::launch::system32("wsl.exe");
        if let Some(w) = crate::wsl::parse(dir) {
            let direct: Vec<OsString> = vec!["-d".into(), w.distro.clone().into(), "--cd".into(), w.linux.clone().into()];
            let via_wt = wt.as_ref().map(|wt| {
                let args: Vec<OsString> =
                    vec![wsl.clone().into(), "-d".into(), w.distro.replace(';', "\\;").into(), "--cd".into(), w.linux.replace(';', "\\;").into()];
                crate::launch::spawn(wt, &args, None)
            });
            let opened = match via_wt {
                Some(Ok(())) => Ok(()),
                _ => crate::launch::spawn(&wsl, &direct, None),
            };
            return opened.map_err(|e| format!("Não foi possível abrir o terminal do WSL: {e}"));
        }
        let escaped: OsString = dir.to_string_lossy().replace(';', "\\;").into();
        let via_wt = wt.as_ref().map(|wt| crate::launch::spawn(wt, &["-d".into(), escaped], None));
        let opened = match via_wt {
            Some(Ok(())) => Ok(()),
            _ => crate::launch::spawn(&crate::launch::system32(r"WindowsPowerShell\v1.0\powershell.exe"), &[], Some(dir)),
        };
        opened.map_err(|e| format!("Não foi possível abrir o terminal: {e}"))
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let d = dir.as_os_str();
        // $TERMINAL manda; senão o primeiro emulador conhecido instalado, com a flag de pasta de cada um.
        if let Some(t) = std::env::var("TERMINAL").ok().filter(|t| !t.trim().is_empty()) {
            let parts = crate::launch::split_command(&t);
            if let Some(program) = parts.first().and_then(|p| crate::launch::resolve_program(p)) {
                let args: Vec<OsString> = parts[1..].iter().map(OsString::from).collect();
                if crate::launch::spawn(&program, &args, Some(dir)).is_ok() {
                    return Ok(());
                }
            }
        }
        let flag = |f: &'static str| -> Vec<OsString> { vec![f.into(), d.into()] };
        let joined = |f: &str| -> Vec<OsString> {
            let mut s = OsString::from(f);
            s.push(d);
            vec![s]
        };
        let candidates: [(&str, Vec<OsString>); 14] = [
            ("x-terminal-emulator", vec![]),
            ("ghostty", joined("--working-directory=")),
            ("kitty", flag("--directory")),
            ("alacritty", flag("--working-directory")),
            ("foot", joined("--working-directory=")),
            ("wezterm", vec!["start".into(), "--cwd".into(), d.into()]),
            ("kgx", joined("--working-directory=")),
            ("gnome-terminal", joined("--working-directory=")),
            ("konsole", flag("--workdir")),
            ("xfce4-terminal", joined("--working-directory=")),
            ("tilix", flag("-w")),
            ("terminator", joined("--working-directory=")),
            ("st", vec![]),
            ("xterm", vec![]),
        ];
        // O emulador nasce na pasta do repositório (st/xterm só sabem herdar a pasta atual);
        // como o programa já foi resolvido para um caminho absoluto, isso não afeta a busca.
        for (program, args) in &candidates {
            if let Some(path) = crate::launch::find_in_path(program)
                && crate::launch::spawn(&path, args, Some(dir)).is_ok()
            {
                return Ok(());
            }
        }
        Err("Nenhum terminal encontrado. Defina a variável TERMINAL com o seu emulador.".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn shell_quote_only_when_needed() {
        assert_eq!(shell_quote("/home/ana/foto.png"), "/home/ana/foto.png");
        assert_eq!(shell_quote("/home/ana/Minhas Fotos/a b.png"), "'/home/ana/Minhas Fotos/a b.png'");
        assert_eq!(shell_quote("/tmp/it's"), r"'/tmp/it'\''s'");
        assert_eq!(shell_quote("/tmp/$HOME"), "'/tmp/$HOME'");
        // `\'` no nome: no fish, dentro de aspas, isso fecharia errado.
        assert_eq!(shell_quote(r"/tmp/a\'b"), r"'/tmp/a'\\''\''b'");
    }

    #[test]
    fn dropped_paths_are_joined_with_trailing_space() {
        let paths = [PathBuf::from("/a/x.txt"), PathBuf::from("/a/y z.txt")];
        if !cfg!(windows) {
            assert_eq!(dropped_paths_text(&paths, false), "/a/x.txt '/a/y z.txt' ");
        }
        assert_eq!(dropped_paths_text(&[PathBuf::from(r"C:\Users\Ana\a b.png")], true), "'/mnt/c/Users/Ana/a b.png' ");
    }

    #[test]
    fn keys_follow_xterm_with_modifiers() {
        let none = egui::Modifiers::NONE;
        let ctrl = egui::Modifiers::CTRL;
        let k = |key, m, app| key_bytes(key, m, app).map(|b| String::from_utf8(b).unwrap());
        assert_eq!(k(Key::ArrowUp, none, false).as_deref(), Some("\x1b[A"));
        assert_eq!(k(Key::ArrowUp, none, true).as_deref(), Some("\x1bOA"));
        assert_eq!(k(Key::ArrowUp, ctrl, true).as_deref(), Some("\x1b[1;5A"), "modificador ignora o modo de aplicação");
        assert_eq!(k(Key::ArrowLeft, egui::Modifiers::SHIFT, false).as_deref(), Some("\x1b[1;2D"));
        assert_eq!(k(Key::End, egui::Modifiers::ALT, false).as_deref(), Some("\x1b[1;3F"));
        assert_eq!(k(Key::F1, none, false).as_deref(), Some("\x1bOP"));
        assert_eq!(k(Key::F5, none, false).as_deref(), Some("\x1b[15~"));
        assert_eq!(k(Key::F12, egui::Modifiers::SHIFT, false).as_deref(), Some("\x1b[24;2~"));
        assert_eq!(k(Key::Delete, ctrl, false).as_deref(), Some("\x1b[3;5~"));
        assert_eq!(key_bytes(Key::W, ctrl, false), Some(vec![0x17]));
        assert_eq!(key_bytes(Key::Backspace, ctrl, false), Some(vec![0x17]));
        assert_eq!(key_bytes(Key::Space, ctrl, false), Some(vec![0]));
        assert_eq!(alt_char(Key::B, false), Some(b'b'));
        assert_eq!(alt_char(Key::B, true), Some(b'B'));
        assert_eq!(alt_char(Key::Num3, false), Some(b'3'));
        assert_eq!(alt_char(Key::Enter, false), None);
    }

    #[test]
    fn finds_urls_without_trailing_punctuation() {
        let urls = |s: &str| find_urls(&s.chars().collect::<Vec<_>>());
        assert_eq!(urls("veja https://github.com/x/y."), vec![(5, 27, "https://github.com/x/y".to_string())]);
        assert_eq!(urls("(http://a.b/c_(d)) e file:///tmp/z"), vec![(1, 17, "http://a.b/c_(d)".to_string())], "file: não vira link");
        assert_eq!(urls("\"https://x.io\"")[0].2, "https://x.io");
        assert!(urls("sem link http:// aqui").is_empty());
    }

    #[test]
    fn paste_and_drops_cannot_inject_controls() {
        assert_eq!(sanitize_paste("a\nb\r\nc\td"), "a\rb\rc\td");
        assert_eq!(sanitize_paste("x\x1b[201~\x15rm -rf ~\x03\u{9b}y"), "x[201~rm -rf ~y");
        assert_eq!(powershell_quote(r"C:\Users\Ana\foto.png"), r"C:\Users\Ana\foto.png");
        assert_eq!(powershell_quote(r"C:\a $env:x`(b).png"), r"'C:\a $env:x`(b).png'");
        assert_eq!(powershell_quote("C:\\it's\u{2019}"), "'C:\\it''s\u{2019}\u{2019}'");
    }

    #[test]
    fn only_web_links_open() {
        assert!(is_web_url("https://github.com") && is_web_url("HTTP://x.io"));
        for bad in ["file:///usr/bin/xterm", "javascript:alert(1)", "smb://host/share", "ssh://x", "/etc/passwd", "http:/"] {
            assert!(!is_web_url(bad), "{bad}");
        }
    }

    #[test]
    fn search_is_literal() {
        assert_eq!(regex_escape("a.b*(c)"), r"a\.b\*\(c\)");
        assert!(RegexSearch::new(&regex_escape("x[1]+?")).is_ok());
    }
}
