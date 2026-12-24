//! Reiter „Accounts“ (nur für Admins): Accounts anlegen, Rollen und Rechte vergeben, sperren. root sieht hier auch das Protokoll aller Aktionen.

use crate::lang::{english, t, tr};
use crate::update::newer;
use crate::format;
use crate::link::Link;
use crate::theme::{Palette, pt};
use crate::widgets::{Kind, ask, button, card, field, icon_button, label_switch, notice, pill, title};
use gpui_kit::assets::IconName as L;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rustrack_shared::protocol::{AccountList, AuditEntry, AuditKind, Recording};
use rustrack_shared::rights::{Account, Folder, Rights, Role, Scope, Screen, SudoFolder, SudoRule};
use rustrack_shared::{Op, Reply};

struct Form {
    new: bool,
    account: Account,
    name: Entity<InputState>,
    password: Entity<InputState>,
    units: Entity<InputState>,
    folder: Entity<InputState>,
    folder_write: bool,
    sudo_path: Entity<InputState>,
    sudo_files: Entity<InputState>,
    confirm_delete: bool,
    busy: bool,
    error: Option<SharedString>,
}

enum Page {
    List,
    Form(Box<Form>),
    Audit,
}

/// Das Protokoll und wonach es gefiltert ist
#[derive(Default)]
struct Audit {
    entries: Vec<AuditEntry>,
    /// Die neuesten ohne Suche: Auf Englisch findet der Server die übersetzten Wörter nicht, dann sucht der Client hier.
    latest: Vec<AuditEntry>,
    kind: Option<AuditKind>,
    /// Fehlt bei Agents vor 0.7.0
    recording: Option<Recording>,
    busy: bool,
    /// Zählt die Anfragen, damit eine langsame Antwort keine neuere ersetzt
    asked: usize,
}

const KINDS: [(Option<AuditKind>, &str); 5] = [
    (None, "Alles"),
    (Some(AuditKind::File), "Dateien"),
    (Some(AuditKind::Service), "Dienste"),
    (Some(AuditKind::Login), "Anmeldungen"),
    (Some(AuditKind::Command), "Befehle"),
];

pub struct Accounts {
    link: Link,
    list: AccountList,
    page: Page,
    audit: Audit,
    error: Option<SharedString>,
    /// Filter im Protokoll
    search: Entity<InputState>,
    english: bool,
    _sub: Subscription,
}

/// „*.sh, *.py“ = Endungen, „start.sh, backup.sh“ = Dateien, leer = alle ausführbaren
fn parse_rule(text: &str) -> Result<SudoRule, String> {
    let parts: Vec<&str> = text.split([',', ' ']).map(str::trim).filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        return Ok(SudoRule::All);
    }
    let ext: Vec<String> = parts.iter().filter_map(|p| p.strip_prefix("*.")).map(Into::into).collect();
    match ext.len() {
        0 => Ok(SudoRule::Files(parts.into_iter().map(Into::into).collect())),
        n if n == parts.len() => Ok(SudoRule::Extensions(ext)),
        _ => Err(t("Bitte entweder Dateinamen oder Endungen angeben, nicht beides.").into()),
    }
}

fn rule_text(r: &SudoRule) -> String {
    match r {
        SudoRule::All => t("alle ausführbaren Dateien").into(),
        SudoRule::Files(v) => v.join(", "),
        SudoRule::Extensions(v) => v.iter().map(|e| format!("*.{e}")).collect::<Vec<_>>().join(", "),
    }
}

impl Accounts {
    pub fn new(link: Link, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(t("User, Datei oder Dienst")));
        let _sub = cx.subscribe_in(&search, window, |this, _, ev: &InputEvent, window, cx| {
            if let InputEvent::Change = ev
                && matches!(this.page, Page::Audit)
            {
                this.load_audit(window, cx);
            }
        });
        let mut this = Accounts { link, list: AccountList::default(), page: Page::List, audit: Audit::default(), error: None, search, english: english(), _sub };
        this.refresh(window, cx);
        this
    }

    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        ask(&self.link, Op::Accounts, window, cx, |this: &mut Self, r, _, _| match r {
            Ok(Reply::Accounts(l)) => this.list = l,
            Err(e) => this.error = Some(e.into()),
            _ => {}
        });
    }

    /// Ältere Agents können weder suchen noch aufzeichnen; auf unbekannte Fragen antworten sie nie.
    fn records(&self) -> bool {
        self.link.agent().is_some_and(|a| !newer("0.7.0", &a.version))
    }

    fn show_audit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.audit = Audit { asked: self.audit.asked, ..Default::default() };
        self.search.update(cx, |s, cx| s.set_value("", window, cx));
        self.page = Page::Audit;
        self.load_audit(window, cx);
        if self.records() {
            self.recording(Op::Recording, window, cx);
        }
    }

    fn load_audit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let search = self.search.read(cx).value().trim().to_string();
        self.audit.asked += 1;
        let (asked, all) = (self.audit.asked, search.is_empty());
        let op = if self.records() { Op::AuditSearch { kind: self.audit.kind, search } } else { Op::Audit };
        ask(&self.link, op, window, cx, move |this: &mut Self, r, _, _| match r {
            Ok(Reply::Audit(_)) if this.audit.asked != asked => {}
            Ok(Reply::Audit(a)) => {
                if all || !this.records() {
                    this.audit.latest = a.clone();
                }
                this.audit.entries = a;
            }
            Err(e) => this.error = Some(e.into()),
            _ => {}
        });
        cx.notify();
    }

    fn recording(&mut self, op: Op, window: &mut Window, cx: &mut Context<Self>) {
        ask(&self.link, op, window, cx, |this: &mut Self, r, window, cx| {
            this.audit.busy = false;
            match r {
                Ok(Reply::Recording(r)) => this.audit.recording = Some(r),
                // Ein- oder ausgeschaltet: neuen Stand holen, auch der Eintrag dazu steht jetzt im Protokoll
                r => {
                    this.error = r.err().map(Into::into);
                    this.recording(Op::Recording, window, cx);
                    this.load_audit(window, cx);
                }
            }
        });
    }

    fn open(&mut self, account: Option<Account>, window: &mut Window, cx: &mut Context<Self>) {
        let new = account.is_none();
        let account = account.unwrap_or_default();
        let units = if let Scope::Only(v) = &account.rights.services { v.join(", ") } else { String::new() };
        let mut input = |v: String, hint: &'static str| cx.new(|cx| InputState::new(window, cx).placeholder(hint).default_value(v));
        let form = Form {
            new,
            name: input(account.name.clone(), t("z. B. max")),
            units: input(units, t("z. B. rustrack-app-minecraft")),
            folder: input(String::new(), "/srv/minecraft"),
            folder_write: false,
            sudo_path: input(String::new(), "/opt/skripte"),
            sudo_files: input(String::new(), t("leer = alle, *.sh oder backup.sh")),
            password: cx.new(|cx| {
                let s = InputState::new(window, cx).masked(true);
                if new { s.placeholder(t("mindestens 8 Zeichen")) } else { s.placeholder(t("leer = bleibt, wie es ist")) }
            }),
            account,
            confirm_delete: false,
            busy: false,
            error: None,
        };
        self.page = Page::Form(Box::new(form));
        cx.notify();
    }

    fn edit(&mut self, f: impl FnOnce(&mut Form), cx: &mut Context<Self>) {
        if let Page::Form(form) = &mut self.page {
            form.error = None;
            f(form);
        }
        cx.notify();
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Eine alte Meldung gilt nicht mehr: Vielleicht ist der Fehler inzwischen behoben. Sonst bliebe „Speichern“ für immer stumm.
        if let Page::Form(f) = &mut self.page {
            f.error = None;
        }
        // Was schon eingetippt, aber noch nicht hinzugefügt ist, gehört dazu
        self.add_folder(window, cx);
        self.add_sudo(window, cx);
        let Page::Form(f) = &mut self.page else { return };
        if f.error.is_some() {
            return;
        }
        let mut account = f.account.clone();
        account.name = f.name.read(cx).value().trim().to_string();
        if let Scope::Only(v) = &mut account.rights.services {
            *v = f.units.read(cx).value().split([',', ' ']).map(str::trim).filter(|s| !s.is_empty()).map(Into::into).collect();
        }
        let taken = f.new && self.list.accounts.iter().any(|a| a.name == account.name);
        if taken {
            f.error = Some(t("Diesen Account gibt es schon.").into());
            cx.notify();
            return;
        }
        let password = Some(f.password.read(cx).value().to_string()).filter(|p| !p.is_empty());
        f.busy = true;
        self.send(Op::SaveAccount { account, password }, window, cx);
    }

    fn send(&mut self, op: Op, window: &mut Window, cx: &mut Context<Self>) {
        ask(&self.link, op, window, cx, |this: &mut Self, r, window, cx| {
            match (r, &mut this.page) {
                (Err(e), Page::Form(f)) => (f.busy, f.confirm_delete, f.error) = (false, false, Some(e.into())),
                (Ok(_), _) => this.page = Page::List,
                _ => {}
            }
            this.refresh(window, cx);
        });
        cx.notify();
    }

    fn add_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Page::Form(f) = &mut self.page else { return };
        let path = f.folder.read(cx).value().trim().to_string();
        if !path.is_empty() {
            let path = if path.len() > 1 { path.trim_end_matches('/').to_string() } else { path };
            f.account.rights.folders.retain(|x| x.path != path);
            f.account.rights.folders.push(Folder { path, write: f.folder_write });
            f.folder.update(cx, |s, cx| s.set_value("", window, cx));
        }
        cx.notify();
    }

    fn add_sudo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Page::Form(f) = &mut self.page else { return };
        let path = f.sudo_path.read(cx).value().trim().to_string();
        if !path.is_empty() {
            match parse_rule(&f.sudo_files.read(cx).value()) {
                Ok(rule) => {
                    f.error = None;
                    let path = if path.len() > 1 { path.trim_end_matches('/').to_string() } else { path };
                    f.account.rights.sudo.retain(|x| x.path != path);
                    f.account.rights.sudo.push(SudoFolder { path, rule });
                    for e in [&f.sudo_path, &f.sudo_files] {
                        e.update(cx, |s, cx| s.set_value("", window, cx));
                    }
                }
                Err(e) => f.error = Some(e.into()),
            }
        }
        cx.notify();
    }

    fn list_view(&self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let me = self.link.agent().map(|a| a.user.clone()).unwrap_or_default();
        let rows = self.list.accounts.iter().enumerate().map(|(i, a)| {
            let account = a.clone();
            let hover = p.hover;
            let name = if a.name == me { format!("{} (du)", a.name) } else { a.name.clone() };
            h_flex()
                .id(("account", i))
                .h(px(52.))
                .px(px(14.))
                .gap(px(12.))
                .rounded(px(12.))
                .bg(p.tile_bg)
                .border_1()
                .border_color(p.border)
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
                .child(Icon::new(if a.locked { L::Lock } else { L::User }).size(px(18.)).text_color(if a.locked { p.danger } else { p.accent }))
                .child(div().flex_1().min_w_0().truncate().text_size(pt(14.)).child(SharedString::from(name)))
                .child(div().text_size(pt(12.5)).text_color(p.text_secondary).child(if a.locked { t("gesperrt") } else { t(a.role.label()) }))
                .child(Icon::new(L::ChevronRight).size(px(15.)).text_color(p.text_tertiary))
                .on_click(cx.listener(move |this, _, window, cx| this.open(Some(account.clone()), window, cx)))
        });
        v_flex()
            .gap(px(8.))
            .child(
                h_flex()
                    .pb(px(6.))
                    .gap(px(8.))
                    .child(div().flex_1().text_size(pt(12.5)).text_color(p.text_secondary).child(t("Jeder Account ist ein Linux-User auf diesem Server.")))
                    .when(self.is_root(), |d| {
                        d.child(
                            button("audit", Some(L::ScrollText), t("Protokoll"), Kind::Plain, true, p)
                                .on_click(cx.listener(|this, _, window, cx| this.show_audit(window, cx))),
                        )
                    })
                    .child(
                        button("new", Some(L::UserPlus), t("Neuer Account"), Kind::Primary, true, p)
                            .on_click(cx.listener(|this, _, window, cx| this.open(None, window, cx))),
                    ),
            )
            .children(rows)
    }

    /// Admin-Rolle und sudo vergibt nur root; der Agent setzt das durch, hier wird es nur passend angezeigt.
    fn is_root(&self) -> bool {
        self.link.agent().is_some_and(|i| i.uid == 0)
    }

    fn form_view(&self, f: &Form, p: &Palette, cx: &mut Context<Self>) -> Div {
        let a = &f.account;
        let me = !f.new && self.link.agent().is_some_and(|i| i.user == a.name);
        let root = self.is_root();
        // Der Stand auf dem Server zählt, nicht die gerade gewählte Rolle
        let admin = !f.new && self.list.accounts.iter().any(|x| x.name == a.name && x.role == Role::Admin);
        if admin && !me && !root {
            return v_flex()
                .max_w(px(640.))
                .gap(px(14.))
                .child(title(SharedString::from(a.name.clone())))
                .child(notice(L::Lock, p.accent, t("Dieser Account ist Admin. Ändern, sperren oder löschen kann ihn nur root."), p))
                .child(h_flex().child(self.back(t("Zurück"), p, cx)));
        }
        let small = |t: &'static str| div().text_size(pt(12.)).text_color(p.text_secondary).child(t);
        let roles = Role::ALL.into_iter().filter(|r| root || me || *r != Role::Admin).enumerate().map(|(i, r)| {
            pill(("role", i), t(r.label()), a.role == r, p).when(!me, |d| {
                d.on_click(cx.listener(move |this, _, _, cx| {
                    this.edit(
                        |f| {
                            // Die eigene Rolle beginnt mit dem, was die bisherige durfte
                            if r == Role::Custom && f.account.role != Role::Custom {
                                f.account.rights = Rights::of(f.account.role, &f.account.rights);
                            }
                            f.account.role = r;
                        },
                        cx,
                    )
                }))
            })
        });
        let about = match a.role {
            Role::Admin => t("Darf alles, auch Accounts verwalten. Root-Rechte vergeben kann nur root."),
            Role::Operator => t("Prozesse beenden, Dienste und Autostart steuern, Konsole und Dateien."),
            Role::Viewer => t("Nur ansehen: Tasks, Dienste und deren Protokolle."),
            Role::Custom => t("Du legst jedes Recht einzeln fest."),
        };
        let right = |id: &'static str, on: bool, text: &'static str, set: fn(&mut Rights)| {
            label_switch(id, on, text, p).on_click(cx.listener(move |this, _, _, cx| this.edit(|f| set(&mut f.account.rights), cx)))
        };
        let r = &a.rights;
        let custom = v_flex()
            .gap(px(12.))
            .p(px(14.))
            .rounded(px(12.))
            .bg(p.hover)
            .child(right("r-kill", r.kill, t("Prozesse beenden"), |r| r.kill = !r.kill))
            .child(right("r-console", r.console, t("Konsole"), |r| r.console = !r.console))
            .child(right("r-files", r.files, t("Dateien übertragen"), |r| r.files = !r.files))
            .child(right("r-commands", r.commands, t("Befehle in die Konsolen erlaubter Dienste eingeben"), |r| r.commands = !r.commands))
            .child(right("r-auto", r.autostart, t("Autostart anlegen und ändern"), |r| r.autostart = !r.autostart))
            .child(small(t("Dienste starten und stoppen, ihr Protokoll und ihre Konsole ansehen")))
            .child(h_flex().gap(px(8.)).children([(t("keine"), Scope::None), (t("nur bestimmte"), Scope::Only(vec![])), (t("alle"), Scope::All)].into_iter().enumerate().map(
                |(i, (t, s))| {
                    let on = std::mem::discriminant(&r.services) == std::mem::discriminant(&s);
                    pill(("scope", i), t, on, p).on_click(cx.listener(move |this, _, _, cx| this.edit(|f| f.account.rights.services = s.clone(), cx)))
                },
            )))
            .when(matches!(r.services, Scope::Only(_)), |d| d.child(Input::new(&f.units)))
            .child(small(t("Bildschirm")))
            .child(h_flex().gap(px(8.)).children([(t("kein Zugriff"), Screen::None), (t("nur ansehen"), Screen::View), (t("steuern"), Screen::Control)].into_iter().enumerate().map(
                |(i, (t, s))| pill(("screen", i), t, r.screen == s, p).on_click(cx.listener(move |this, _, _, cx| this.edit(|f| f.account.rights.screen = s, cx))),
            )));
        let entry = |id: ElementId, text: String, detail: String| {
            h_flex()
                .h(px(34.))
                .pl(px(12.))
                .pr(px(4.))
                .gap(px(10.))
                .rounded(px(10.))
                .bg(p.hover)
                .text_size(pt(13.))
                .child(div().min_w_0().truncate().child(SharedString::from(text)))
                .child(div().flex_1().min_w_0().truncate().text_size(pt(12.)).text_color(p.text_tertiary).child(SharedString::from(detail)))
                .child(icon_button(id, L::X, p))
        };
        let folders = r.folders.iter().enumerate().map(|(i, x)| {
            let (path, how) = (x.path.clone(), if x.write { t("lesen, schreiben, löschen") } else { t("nur lesen") });
            h_flex().id(("folder", i)).on_click(cx.listener(move |this, _, _, cx| this.edit(|f| f.account.rights.folders.retain(|x| x.path != path), cx))).child(
                entry(("folder-x", i).into(), x.path.clone(), how.into()).flex_1(),
            )
        });
        let sudo = r.sudo.iter().enumerate().map(|(i, x)| {
            let path = x.path.clone();
            h_flex().id(("sudo", i)).on_click(cx.listener(move |this, _, _, cx| this.edit(|f| f.account.rights.sudo.retain(|x| x.path != path), cx))).child(
                entry(("sudo-x", i).into(), x.path.clone(), rule_text(&x.rule)).flex_1(),
            )
        });
        let free = self.list.free_users.iter().take(12).enumerate().map(|(i, n)| {
            let name = n.clone();
            pill(("free", i), n.clone(), false, p).on_click(cx.listener(move |_, _, window, cx| {
                let name = name.clone();
                cx.defer_in(window, move |this, window, cx| {
                    if let Page::Form(f) = &this.page {
                        f.name.update(cx, |s, cx| s.set_value(name, window, cx));
                    }
                });
            }))
        });
        v_flex()
            .max_w(px(640.))
            .gap(px(14.))
            .child(title(if f.new { t("Neuer Account").into() } else { SharedString::from(a.name.clone()) }))
            .when(f.new, |d| {
                d.child(field(t("Name (wird als Linux-User angelegt)"), Input::new(&f.name), p)).when(!self.list.free_users.is_empty(), |d| {
                    d.child(small(t("Oder einen vorhandenen Linux-User übernehmen"))).child(h_flex().flex_wrap().gap(px(8.)).children(free))
                })
            })
            .child(field(if f.new { t("Passwort (bei vorhandenem User freiwillig)") } else { t("Neues Passwort") }, Input::new(&f.password).mask_toggle(), p))
            .child(small(t("Rolle")))
            .child(h_flex().flex_wrap().gap(px(8.)).children(roles))
            .child(small(if me { t("Deine eigene Rolle kann nur root ändern.") } else { about }))
            .when(!root && !me, |d| {
                d.child(small(t("Admins ernennt nur root: als root anmelden oder auf dem Server „sudo rustrack-agent make-admin <Name>“ ausführen.")))
            })
            .when(a.role == Role::Custom, |d| d.child(custom))
            .child(small(t("Zusätzliche Ordner (der eigene Home-Ordner gehört immer dazu)")))
            .children(folders)
            .child(
                h_flex()
                    .gap(px(10.))
                    .child(div().flex_1().child(Input::new(&f.folder)))
                    .child(label_switch("folder-write", f.folder_write, t("auch schreiben"), p).on_click(cx.listener(|this, _, _, cx| {
                        this.edit(|f| f.folder_write = !f.folder_write, cx)
                    })))
                    .child(button("folder-add", None, t("Hinzufügen"), Kind::Plain, true, p).on_click(cx.listener(|this, _, window, cx| this.add_folder(window, cx)))),
            )
            .when(root || !r.sudo.is_empty(), |d| {
                d.child(small(if root {
                    t("Mit sudo ausführen: Ordner und die Dateien darin, die mit Root-Rechten starten dürfen")
                } else {
                    t("Mit sudo ausführen: Vergeben kann das nur root, entfernen auch du")
                }))
                .children(sudo)
            })
            .when(root, |d| {
                d.child(
                    h_flex()
                        .gap(px(10.))
                        .child(div().flex_1().child(Input::new(&f.sudo_path)))
                        .child(div().flex_1().child(Input::new(&f.sudo_files)))
                        .child(button("sudo-add", None, t("Hinzufügen"), Kind::Plain, true, p).on_click(cx.listener(|this, _, window, cx| this.add_sudo(window, cx)))),
                )
            })
            .when(!f.new && !me, |d| {
                d.child(
                    label_switch("locked", a.locked, t("Account sperren"), p)
                        .on_click(cx.listener(|this, _, _, cx| this.edit(|f| f.account.locked = !f.account.locked, cx))),
                )
            })
            .children(f.error.clone().map(|e| notice(L::TriangleAlert, p.danger, tr(&e), p)))
            .when(f.confirm_delete, |d| {
                let del = |with_user: bool| {
                    let name = a.name.clone();
                    cx.listener(move |this: &mut Self, _: &ClickEvent, window, cx| this.send(Op::DeleteAccount { name: name.clone(), with_user }, window, cx))
                };
                d.child(notice(L::TriangleAlert, p.danger, t("Was soll gelöscht werden? Mit dem Linux-User verschwinden auch sein Home-Ordner und seine laufenden Programme."), p)).child(
                    h_flex()
                        .gap(px(8.))
                        .child(button("del-account", None, t("Nur RustRack-Account"), Kind::Danger, true, p).on_click(del(false)))
                        .child(button("del-user", None, t("Auch Linux-User und Dateien"), Kind::Danger, true, p).on_click(del(true)))
                        .child(button("del-no", None, t("Behalten"), Kind::Plain, true, p).on_click(cx.listener(|this, _, _, cx| this.edit(|f| f.confirm_delete = false, cx)))),
                )
            })
            .when(!f.confirm_delete, |d| {
                d.child(
                    h_flex()
                        .gap(px(8.))
                        .child(
                            button("save", Some(L::Check), if f.busy { t("Wird gespeichert …") } else { t("Speichern") }, Kind::Primary, !f.busy, p)
                                .when(!f.busy, |d| d.on_click(cx.listener(|this, _, window, cx| this.save(window, cx)))),
                        )
                        .child(self.back(t("Abbrechen"), p, cx))
                        .child(div().flex_1())
                        .when(!f.new && !me, |d| {
                            d.child(
                                button("delete", Some(L::Trash), t("Löschen …"), Kind::Danger, true, p)
                                    .on_click(cx.listener(|this, _, _, cx| this.edit(|f| f.confirm_delete = true, cx))),
                            )
                        }),
                )
            })
    }

    fn back(&self, label: &'static str, p: &Palette, cx: &mut Context<Self>) -> Stateful<Div> {
        button("back", None, label, Kind::Plain, true, p).on_click(cx.listener(|this, _, _, cx| {
            this.page = Page::List;
            cx.notify();
        }))
    }

    fn audit_view(&self, p: &Palette, cx: &mut Context<Self>) -> Div {
        let needle = self.search.read(cx).value().trim().to_lowercase();
        let translated = |e: &&AuditEntry| tr(&e.action).to_lowercase().contains(&needle) || (!self.records() && e.user.to_lowercase().contains(&needle));
        let mut rows: Vec<&AuditEntry> = if self.records() { self.audit.entries.iter().collect() } else { vec![] };
        if !self.records() || (english() && !needle.is_empty()) {
            let more: Vec<_> = self.audit.latest.iter().filter(translated).filter(|e| !rows.contains(e)).collect();
            rows.extend(more);
            rows.sort_by_key(|e| std::cmp::Reverse(e.time));
        }
        let head = h_flex()
            .gap(px(8.))
            .child(div().flex_1().child(title(t("Protokoll"))))
            .child(div().w(px(240.)).child(Input::new(&self.search).prefix(Icon::new(L::Search).size(px(14.))).cleanable(true)))
            .child(
                button("audit-reload", Some(L::RefreshCw), t("Aktualisieren"), Kind::Plain, true, p)
                    .on_click(cx.listener(|this, _, window, cx| this.load_audit(window, cx))),
            )
            .child(self.back(t("Zurück"), p, cx));
        let small = |text: &'static str| div().text_size(pt(12.5)).text_color(p.text_secondary).child(text);
        let recording = match &self.audit.recording {
            _ if !self.records() => small(t("Die letzten 250 Aktionen in RustRack, nur für root sichtbar. Was jemand mit einem anderen Programm macht (PuTTY, FileZilla …), zeichnet erst ein Agent ab 0.7.0 auf.")),
            None => div(),
            Some(r) => {
                let on = r.on;
                let busy = self.audit.busy.then(|| small(t("Einen Moment, das kann eine Minute dauern …")));
                let switch = label_switch("recording", on, t("Auch aufzeichnen, was an RustRack vorbei geschieht"), p).when(!self.audit.busy, |d| {
                    d.on_click(cx.listener(move |this, _, window, cx| {
                        (this.audit.busy, this.error) = (true, None);
                        this.recording(Op::SetRecording { on: !on }, window, cx);
                        cx.notify();
                    }))
                });
                let text = if on {
                    t("Der Server schreibt mit, wer sich anmeldet, Befehle ausführt und Dateien ändert oder überträgt, egal mit welchem Programm. Einträge erscheinen nach einigen Sekunden. Wer sudo hat, kann das umgehen.")
                } else {
                    t("Aus: Es fehlt, was jemand mit PuTTY, FileZilla, FTP oder in der Konsole macht. Einschalten installiert bei Bedarf „auditd“ auf dem Server. Befehle werden im Wortlaut gespeichert, auch Passwörter darin. Sag den anderen Usern Bescheid.")
                };
                card(p)
                    .gap(px(8.))
                    .child(switch)
                    .child(small(text))
                    .children(busy)
                    .children(r.problem.as_ref().map(|e| notice(L::TriangleAlert, p.danger, tr(e), p)))
            }
        };
        let kinds = self.records().then(|| {
            h_flex().gap(px(6.)).flex_wrap().children(KINDS.into_iter().enumerate().map(|(i, (kind, name))| {
                pill(("kind", i), tr(name), self.audit.kind == kind, p).on_click(cx.listener(move |this, _, window, cx| {
                    this.audit.kind = kind;
                    this.load_audit(window, cx);
                }))
            }))
        });
        let via = |v: &str| v.split(" · ").map(tr).collect::<Vec<_>>().join(" · ");
        v_flex().gap(px(10.)).child(head).child(recording).children(kinds).child(
            v_flex().children(rows.is_empty().then(|| div().py(px(12.)).text_size(pt(12.5)).text_color(p.text_tertiary).child(t("Keine Einträge.")))).children(rows.into_iter().map(|e| {
                h_flex()
                    .items_start()
                    .gap(px(12.))
                    .py(px(6.))
                    .border_b_1()
                    .border_color(p.border)
                    .text_size(pt(12.5))
                    .child(div().w(px(130.)).flex_shrink_0().text_color(p.text_tertiary).child(SharedString::from(format::time(e.time as i64))))
                    .child(div().w(px(90.)).flex_shrink_0().truncate().child(SharedString::from(e.user.clone())))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(SharedString::from(tr(&e.action)))
                            .children(e.error.clone().map(|e| div().text_color(p.danger).child(SharedString::from(tr(&e))))),
                    )
                    .children((!e.via.is_empty()).then(|| div().w(px(170.)).flex_shrink_0().truncate().text_color(p.text_tertiary).child(SharedString::from(via(&e.via)))))
            })),
        )
    }
}

impl Render for Accounts {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.english != english() {
            self.english = english();
            self.search.update(cx, |s, cx| s.set_placeholder(t("User, Datei oder Dienst"), window, cx));
        }
        let p = Palette::current(cx);
        let page = match &self.page {
            Page::List => self.list_view(&p, cx),
            Page::Form(f) => self.form_view(f, &p, cx),
            Page::Audit => self.audit_view(&p, cx),
        };
        let error = self.error.clone().map(|e| {
            notice(L::TriangleAlert, p.danger, tr(&e), &p).id("error").cursor_pointer().on_click(cx.listener(|this, _, _, cx| {
                this.error = None;
                cx.notify();
            }))
        });
        div().id("accounts").size_full().overflow_y_scroll().child(v_flex().px(px(18.)).py(px(14.)).gap(px(10.)).children(error).child(page))
    }
}

#[cfg(test)]
mod tests {
    use super::{SudoRule, parse_rule};

    #[test]
    fn sudo_rules_from_text() {
        assert_eq!(parse_rule("  "), Ok(SudoRule::All));
        assert_eq!(parse_rule("*.sh, *.py"), Ok(SudoRule::Extensions(vec!["sh".into(), "py".into()])));
        assert_eq!(parse_rule("a.sh b.sh"), Ok(SudoRule::Files(vec!["a.sh".into(), "b.sh".into()])));
        assert!(parse_rule("*.sh a").is_err());
    }
}
