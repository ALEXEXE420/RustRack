//! Arbeitsfläche eines verbundenen Servers: die Reiter. Was der Account nicht darf, fehlt.

use crate::lang::t;
use crate::tf;
use crate::accounts::Accounts;
use crate::consoles::{self, Consoles};
use crate::files::{Files, OpenTerminal, ToAutostart};
use crate::link::Link;
use crate::screen::ScreenView;
use crate::services::Services;
use crate::tasks::Tasks;
use crate::theme::{Palette, pt};
use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rustrack_shared::Snapshot;
use rustrack_shared::rights::Screen;
use std::path::PathBuf;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Tasks,
    Services,
    Console,
    Files,
    Screen,
    Accounts,
}

impl Tab {
    fn look(self) -> (L, &'static str) {
        match self {
            Tab::Tasks => (L::Activity, t("Tasks")),
            Tab::Services => (L::Cog, "Autostart"),
            Tab::Console => (L::SquareTerminal, t("Konsole")),
            Tab::Files => (L::Folder, t("Dateien")),
            Tab::Screen => (L::Monitor, t("Bildschirm")),
            Tab::Accounts => (L::Users, t("Accounts")),
        }
    }
}

pub struct Workspace {
    pub link: Link,
    tab: Tab,
    tasks: Entity<Tasks>,
    // erst beim ersten Öffnen angelegt, danach bleiben sie samt laufender Sitzung bestehen
    services: Option<Entity<Services>>,
    console: Option<Entity<Consoles>>,
    files: Option<Entity<Files>>,
    screen: Option<Entity<ScreenView>>,
    accounts: Option<Entity<Accounts>>,
}

impl Workspace {
    pub fn new(link: Link, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let tasks = cx.new(|cx| Tasks::new(link.clone(), window, cx));
        Workspace { link, tab: Tab::Tasks, tasks, services: None, console: None, files: None, screen: None, accounts: None }
    }

    pub fn set_snapshot(&mut self, s: Snapshot, cx: &mut Context<Self>) {
        self.tasks.update(cx, |t, cx| t.set_snapshot(s, cx));
    }

    fn tabs(&self) -> Vec<Tab> {
        let r = self.link.rights();
        let mut v = vec![Tab::Tasks, Tab::Services];
        for (tab, may) in
            [(Tab::Console, consoles::available(&self.link)), (Tab::Files, r.files), (Tab::Screen, r.screen != Screen::None), (Tab::Accounts, r.accounts)]
        {
            if may {
                v.push(tab);
            }
        }
        v
    }

    /// Warum Reiter fehlen: Sonst sucht man sie vergeblich.
    fn missing(&self) -> Option<SharedString> {
        let r = self.link.rights();
        match self.link.agent() {
            None => Some(t("Bildschirm und Accounts fehlen, weil du ohne Agent verbunden bist.").into()),
            Some(a) if !r.accounts && r.screen == Screen::None => {
                Some(tf!("Bildschirm und Accounts fehlen: Deine Rolle ist „{}“. Zum Admin machen kann dich nur root.", t(a.role.label())).into())
            }
            Some(_) => None,
        }
    }

    /// Zeigt die Dateien und fragt dort, wohin mit diesen; `false`, wenn der Account keine Dateien sehen darf.
    pub fn offer(&mut self, files: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.link.rights().files {
            return false;
        }
        self.open(Tab::Files, window, cx);
        if let Some(f) = &self.files {
            f.update(cx, |f, cx| f.offer(files, cx));
        }
        true
    }

    pub fn working(&self, cx: &App) -> bool {
        self.files.as_ref().is_some_and(|f| f.read(cx).working())
    }

    fn open(&mut self, tab: Tab, window: &mut Window, cx: &mut Context<Self>) {
        self.tab = tab;
        let link = self.link.clone();
        match tab {
            Tab::Tasks => {}
            Tab::Services => {
                self.services.get_or_insert_with(|| cx.new(|cx| Services::new(link, window, cx)));
            }
            Tab::Console => {
                let t = self.console.get_or_insert_with(|| cx.new(|cx| Consoles::new(link, window, cx))).clone();
                t.update(cx, |t, cx| t.focus(window, cx));
            }
            Tab::Files => {
                if self.files.is_none() {
                    let files = cx.new(|cx| Files::new(link, window, cx));
                    cx.subscribe_in(&files, window, |this, _, f: &ToAutostart, window, cx| {
                        this.open(Tab::Services, window, cx);
                        if let Some(s) = &this.services {
                            s.update(cx, |s, cx| s.add_file(&f.dir, &f.file, f.executable, window, cx));
                        }
                    })
                    .detach();
                    cx.subscribe_in(&files, window, |this, _, t: &OpenTerminal, window, cx| {
                        this.open(Tab::Console, window, cx);
                        if let Some(c) = &this.console {
                            c.update(cx, |c, cx| c.open_shell(Some(t.0.clone()), window, cx));
                        }
                    })
                    .detach();
                    self.files = Some(files);
                }
            }
            Tab::Screen => {
                self.screen.get_or_insert_with(|| cx.new(|cx| ScreenView::new(link, window, cx)));
            }
            Tab::Accounts => {
                self.accounts.get_or_insert_with(|| cx.new(|cx| Accounts::new(link, window, cx)));
            }
        }
        if let Some(s) = &self.services {
            s.update(cx, |s, _| s.visible = tab == Tab::Services);
        }
        if let Some(c) = &self.console {
            c.update(cx, |c, _| c.visible = tab == Tab::Console);
        }
        cx.notify();
    }
}

impl Render for Workspace {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::current(cx);
        let tabs = self.tabs().into_iter().enumerate().map(|(i, tab)| {
            let ((icon, label), on, hover) = (tab.look(), tab == self.tab, p.hover);
            h_flex()
                .id(("tab", i))
                .h(px(30.))
                .px(px(13.))
                .gap(px(7.))
                .rounded_full()
                .cursor_pointer()
                .tab_index(0)
                .text_size(pt(13.))
                .when(on, |d| d.bg(p.accent).text_color(p.accent_text))
                .when(!on, |d| d.text_color(p.text_secondary).hover(move |s| s.bg(hover)))
                .child(Icon::new(icon).size(px(15.)))
                .child(label)
                .on_click(cx.listener(move |this, _, window, cx| this.open(tab, window, cx)))
        });
        let view: AnyView = match self.tab {
            Tab::Services => self.services.clone().map(Into::into),
            Tab::Console => self.console.clone().map(Into::into),
            Tab::Files => self.files.clone().map(Into::into),
            Tab::Screen => self.screen.clone().map(Into::into),
            Tab::Accounts => self.accounts.clone().map(Into::into),
            Tab::Tasks => None,
        }
        .unwrap_or_else(|| self.tasks.clone().into());
        v_flex()
            .size_full()
            .child(
                h_flex().flex_shrink_0().px(px(18.)).pt(px(10.)).gap(px(14.)).child(
                    h_flex().flex_shrink_0().p(px(3.)).gap(px(2.)).rounded_full().bg(p.tile_bg).border_1().border_color(p.border).children(tabs),
                )
                .children(self.missing().map(|m| div().flex_1().min_w_0().text_size(pt(12.)).text_color(p.text_secondary).child(m))),
            )
            .child(div().flex_1().min_h_0().child(view))
    }
}
