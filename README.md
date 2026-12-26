<img src="docs/bilder/logo.png" width="96" alt="">

# RustRack

**Linux-Server vom Windows-PC aus verwalten: Prozesse, Dienste, Konsolen, Dateien, Bildschirm und Accounts in einem Fenster.**
Komplett in Rust, mit einer Oberfläche aus Glas.

![Tasks: Auslastung, Ping und Prozesse](docs/bilder/tasks.png)

RustRack verbindet sich über SSH. Auf dem Server braucht es keinen offenen Port außer SSH und keine Weboberfläche. Wer mehr will
als die normalen Rechte seines Linux-Users, lässt RustRack einen kleinen Agent einrichten: Damit bekommen Freunde oder Kollegen
eigene Accounts, die zum Beispiel nur einen Spieleserver neu starten dürfen.

| Dateien mit Rechtsklick-Menü | Konsole eines Spieleservers |
|---|---|
| ![Dateien](docs/bilder/dateien.png) | ![Konsole](docs/bilder/konsole.png) |
| **Autostart und Dienste** | **Accounts mit Rollen** |
| ![Autostart](docs/bilder/autostart.png) | ![Accounts](docs/bilder/accounts.png) |
| **Aussehen und Sprache** | |
| ![Einstellungen](docs/bilder/einstellungen.png) | |

## Loslegen

1. `RustRack-windows-x86_64.exe` von den [Releases](https://github.com/ALEXEXE420/RustRack/releases/latest) laden und starten.
   Eine Installation ist nicht nötig. (Selbst bauen: siehe unten.)
2. Mit dem **+** einen Server anlegen: Adresse, Benutzer und Passwort oder SSH-Schlüssel.
3. Beim ersten Verbinden den Fingerabdruck des Servers bestätigen.
4. Den Agent einrichten lassen oder ohne Agent weitermachen. Später geht es über den Knopf „Agent installieren“ oben rechts.

Der Server braucht systemd (z. B. Debian, Ubuntu, Fedora, Arch) auf x86_64 oder ARM64.

## Funktionen

- **Server und SSH-Login** mit Passwort oder Schlüssel; den Agent installiert RustRack auf Wunsch selbst
- **Tasks**, **Autostart** (systemd-Dienste samt Protokoll, eigene Dienste als `rustrack-app-*`), **Konsole**, **Dateien** (SFTP),
  **Bildschirm** (VNC) und **Accounts**; Reiter ohne Recht erscheinen nicht
- Die CPU-Kachel zeigt die **Auslastung** in Worten: Load Average der letzten Minute im Verhältnis zu den Kernen (niedrig unter
  50 %, mittel unter 80 %, hoch bis 100 %, darüber überlastet). Die Werte für 1, 5 und 15 Minuten erscheinen beim Drüberfahren
- Die Netzwerk-Kachel zeigt den **Ping** zum Server, gemessen über die SSH-Verbindung (grün unter 80 ms, gelb unter 200 ms)
- **Aussehen** in den Einstellungen: hell, dunkel oder schwarz (OLED); Hintergrund aus HyperGlass, Mica, Mica Alt, Acryl oder
  einfarbig; eigenes Material für die Pop-up-Menüs; Regler für das Glas. Mica und Acryl brauchen Windows 11 ab 22H2
- **Sprache:** Deutsch oder Englisch
- **MCP-Server** für KI-Assistenten, in den Einstellungen einzuschalten
- **Updates** über GitHub Releases, unterschrieben

Ohne Agent gehen Tasks, Autostart, Konsole und Dateien mit den Rechten des Linux-Users; Accounts, sudo-Ordner und Bildschirm
brauchen den Agent.

## Bauen

Braucht die Visual Studio Build Tools und `rustup`:

```powershell
rustup toolchain install 1.100.0-x86_64-pc-windows-msvc -t x86_64-unknown-linux-musl,aarch64-unknown-linux-musl
tools\build.ps1        # dist\RustRack.exe, der Agent steckt darin
tools\build.ps1 -Dev   # schneller Build zum Entwickeln
tools\test.ps1         # alle Tests, auch gegen einen echten Linux-Server im Container (Docker, Python)
tools\testserver\start.ps1   # Testserver zum Ausprobieren: 127.0.0.1:2222, alex / test1234
```

## Aufbau

| Ordner | Inhalt |
|---|---|
| `client/` | RustRack: Programm auf dem eigenen Rechner (GPUI, HyperGlass) |
| `server/` | RustRack Agent: systemd-Dienst auf dem Linux-Server |
| `shared/` | Nachrichten und die Auswertung von `/proc`, von beiden Seiten benutzt |
| `crates/rf-glass/` | HyperGlass aus rustyfiles, unverändert übernommen |
| `tools/` | Bauen, Testen, Veröffentlichen |

## Verbindung

Der Agent öffnet keinen Netzwerk-Port. Er lauscht auf `/run/rustrack/agent.sock`; der Client startet über SSH
`rustrack-agent bridge`, das die SSH-Verbindung mit diesem Socket verbindet. Verschlüsselung und Login kommen so von SSH, und
der Linux-Kernel sagt dem Agent, welcher User anfragt (`SO_PEERCRED`).

## Accounts und Rechte

Jeder Account ist ein Linux-User. Das Passwort steht deshalb nur als Hash in `/etc/shadow`, wo SSH es prüft. Wer den Agent installiert, ist der erste Admin.

| Rolle | darf |
|---|---|
| Admin | alles, auch Accounts verwalten, aber keine Root-Rechte vergeben |
| Operator | Tasks, Dienste samt ihrer Konsolen, Konsole, Dateien |
| Betrachter | Tasks, Dienste und deren Protokolle ansehen |
| Eigene Rolle | einzeln gewählt, auch einzelne Dienste |

- Accounts ohne Konsole bekommen den Agent als Login-Shell. Er lässt nur RustRack und, mit dem Recht „Dateien“, SFTP durch.
- Zusätzliche Ordner werden per ACL freigegeben. Was der Linux-User sonst lesen darf, sieht er auch über SFTP.
- sudo-Ordner: Der Agent führt nur Dateien aus, die allein root ändern kann, und lehnt Freigaben ab, die das aufweichen.
- Das Recht „Dateien“ nur Leuten geben, denen man auf dem Server vertraut: Sie können auch Startdateien im eigenen Home ändern.
  Port-Weiterleitungen über SSH regelt nicht RustRack, sondern `AllowTcpForwarding` in der `sshd_config`.
- Ordner unter `/opt`, `/var/lib`, `/var/log`, `/var/cache` und `/snap` gibt nur root frei.
- Wer Dienste als anderer User anlegen oder root-Prozesse beenden will, muss Admin sein.
- **Root-Rechte vergibt nur root** (als `root` angemeldet). Andere Admins können niemanden zum Admin machen, keine sudo-Ordner
  vergeben, keine Dienste als root oder als User mit sudo anlegen und andere Admins oder User mit sudo nicht übernehmen. Darf root
  sich nicht über SSH anmelden, geht es auf dem Server: `sudo rustrack-agent make-admin <Name>`.
- Das gilt innerhalb von RustRack. Wer auf dem Server selbst sudo hat, ist dort für Linux root.
- **Protokoll, nur für root:** Unter Accounts → Protokoll stehen die letzten 250 Aktionen, auf Wunsch nur Dateien, Dienste, Anmeldungen
  oder Befehle. Die Suche geht über das ganze gespeicherte Protokoll. Es liegt in `/var/lib/rustrack/audit.log` und `commands.log`
  (je bis zu 8 MB, danach fallen die ältesten Einträge weg).

### Aufzeichnen, was an RustRack vorbei geschieht

Ohne Aufzeichnung stehen im Protokoll nur Aktionen in RustRack. Mit dem Schalter auf der Protokollseite (nur root, von Haus aus aus)
schreibt der Linux-Kernel über `auditd` mit, egal welches Programm jemand benutzt:

- An- und Abmeldungen mit IP-Adresse und abgelehnte Anmeldungen (je User und Adresse höchstens eine in der Stunde),
- eingegebene Befehle aus PuTTY, `ssh`, der RustRack-Konsole und dem Bildschirm, auch nach `sudo` und `su` unter dem Namen dessen, der sich
  angemeldet hat, dazu Cron-Jobs und Hintergrunddienste der User (gleiche nur einmal am Tag),
- Hoch- und Herunterladen, Löschen, Verschieben, Umbenennen über FileZilla, WinSCP, scp, rsync, FTP (vsftpd, ProFTPD, Pure-FTPd) und
  Samba, und was andere Programme an Dateien ändern.

Das Einschalten installiert bei Bedarf `auditd` und legt Regeln in `/etc/audit/rules.d/70-rustrack.rules` ab; Ausschalten entfernt die
Regeln wieder, `auditd` bleibt. An den SSH-Einstellungen ändert sich nichts.

Was man wissen sollte:

- **Nicht lückenlos.** Wer root ist oder sudo hat, kann das Protokoll abschalten oder löschen. Abschalten steht meist noch darin, und
  der Agent schaltet die Aufzeichnung nach spätestens einer Minute wieder ein. Aktionen in Web-Panels, Datenbanken, Docker-Containern
  oder über NFS lassen sich oft keiner Person zuordnen und fehlen. Reines Lesen (`cat`) steht nur als Befehl da. Was ein Skript oder Programm
  selbst startet, steht nicht einzeln da, ebenso reines Ansehen (`ls`) und Änderungen in temporären Ordnern.
- **Passwörter:** Befehle und Eingaben in Dienst-Konsolen stehen im Wortlaut im Protokoll. Übliche Angaben wie `--password=…` werden
  verdeckt, andere nicht. Lesen können sie root und alle mit sudo.
- **Bescheid sagen:** Wer andere auf den Server lässt, sollte ihnen sagen, dass aufgezeichnet wird. Je nach Land ist das Pflicht.
- **Container** (LXC, OpenVZ, Docker) dürfen den Kernel nicht überwachen. Dort sagt der Schalter, dass es nicht geht.

## Konsolen

Der Reiter „Konsole“ hat eine Hauptkonsole (SSH), mit „Neue Konsole“ weitere daneben (bis zu fünf je Server), und je einen Tab für jeden Dienst, den RustRack angelegt hat. systemd startet so
einen Dienst über `rustrack-agent console`: Das gibt dem Befehl ein eigenes Terminal und merkt sich die letzten Ausgaben. Der Dienst
läuft deshalb weiter, wenn das Fenster zugeht oder der Agent neu startet.

- Ansehen darf, wer den Dienst starten und stoppen darf. Eingeben braucht zusätzlich das Recht „Befehle“.
- In die Konsole eines Dienstes, der als root läuft, tippt nur root.
- Strg+C, Strg+D, Strg+Z und Strg+\\ gehen nicht an Dienste, damit niemand versehentlich den Server beendet.
- Dienste aus älteren Versionen einmal bearbeiten und mit „Jetzt neu starten“ speichern, dann haben auch sie eine Konsole.

Unter „Dateien“ legt „Zum Autostart“ für die ausgewählte Datei einen Dienst an. Befehl, Ordner und Name sind vorausgefüllt.
„Im Terminal öffnen“ (Rechtsklick) öffnet einen weiteren Konsolen-Tab, der in diesem Ordner beginnt; das X schließt ihn wieder.

## Dateien auf dem Server

- **Rechtsklick:** Öffnen, Bearbeiten, Entpacken, Ausschneiden, Kopieren, Einfügen, Verschieben nach …, Umbenennen, Neuer
  Ordner, Im Terminal öffnen, Zum Autostart, Pfad kopieren, Herunterladen, Löschen. Tasten: Strg+C/X/V/A, Entf, F2, Enter,
  Rücktaste (ein Ordner höher), Esc.
- **Ziehen:** Einträge auf einen Ordner oder auf den Pfeil nach oben ziehen verschiebt sie. Dateien aus Windows hineinziehen lädt
  sie hoch.
- **Nichts wird überschrieben:** Eine Kopie mit vorhandenem Namen heißt „name (Kopie)“. Gibt es beim Verschieben einen Namen
  schon, wird gar nichts verschoben.
- **Entpacken** legt einen neuen Ordner neben dem Archiv an (zip, rar, 7z, tar, tar.gz …). Dafür nutzt RustRack, was der Server
  hat (unzip, python3, bsdtar, 7z, unrar, tar). Fehlt alles, sagt die Meldung, was zu installieren ist.
- **Texteditor:** Textdateien bis 5 MB öffnen sich in einem eigenen Fenster (Doppelklick oder Rechtsklick). Gespeichert wird
  sicher über eine Zwischendatei; Rechte, Besitzer, Verknüpfungen und Windows-Zeilenenden bleiben. Hat jemand die Datei
  inzwischen auf dem Server geändert, fragt RustRack vor dem Überschreiben.
- **Speicher:** Über der Adresszeile steht der Speicher des ganzen Servers; ein Klick zeigt die einzelnen Festplatten, ein Klick auf
  eine Platte öffnet sie. Gelesen mit `df`. Accounts ohne Konsole sehen nur die Systemplatte (über SFTP), kopieren über SFTP und
  können nicht entpacken.

Uploads haben kein Größenlimit. Vorher prüft RustRack den freien Platz. Bis eine Datei vollständig da ist, heißt sie auf dem Server
`name.xxxxxxxx.teil`; erst dann ersetzt sie eine vorhandene. Nach einem Abbruch lädt man dieselbe Datei noch einmal in denselben
Ordner hoch, ab 8 MB geht es dort weiter. Wer nicht fortsetzen will, löscht die `.teil`-Datei.

## Bildschirm

„Einrichten“ installiert TigerVNC, Openbox und xterm. Der Bildschirm läuft als eigener Linux-User `rustrack-desktop` und ist nur
über den Agent erreichbar. Bei „nur ansehen“ wirft der Agent alle Eingaben weg, nicht erst der Client.

## MCP

Unter Einstellungen → KI-Assistenten den Zugriff erlauben und die gewünschten Programme verbinden, danach diese neu starten. RustRack
trägt sich dabei in deren Einstellungen ein (Claude Code, Claude Desktop, ChatGPT-App und Codex, Grok Build, Gemini CLI, GitHub
Copilot, Cursor, Windsurf, LM Studio) und legt eine Sicherung daneben. Für andere Programme zeigt die Seite den Eintrag zum Kopieren.
Webseiten im Browser gehen nicht: Der Assistent muss auf dem PC laufen, denn er startet `RustRack.exe --mcp`.

Er arbeitet nur, solange das Fenster offen ist, hat die Rechte des angemeldeten Accounts und sieht kein Passwort. Jede Änderung fragt im Fenster nach, bis du ihre
Art unter „Ohne Nachfrage erlauben“ freigibst (Befehle, Schreiben, Löschen, Dienste, Prozesse). Lesen geht ohne Rückfrage, auch
Dateien, die der Account lesen darf.

## In Rusty-Files

![RustRack auf seiner Seite in Rusty-Files](docs/bilder/rusty-files.png)

RustRack kann als Add-on in [Rusty-Files](https://github.com/gelenmedya/rustyfiles) sitzen: ein Eintrag in der Seitenleiste
unter „Cloud und Linux“, RustRack rechts im Fenster, und im Rechtsklick-Menü „Auf Server hochladen“ mit den eigenen Servern.
Nach der Wahl des Servers öffnen sich seine Ordner; hochgeladen wird erst mit „Hierher hochladen“. Rusty-Files braucht dafür
eine passende Änderung, die es dort noch nicht gibt.

- RustRack bleibt ein eigenes Programm. Rusty-Files startet es mit `--docked` und legt das Fenster ohne Rahmen über seine
  Seite (`client/src/dock.rs`). Der Knopf neben „Server“ macht wieder ein eigenes Fenster daraus.
- Beide reden über eine Named Pipe, die nur derselbe Windows-User öffnen darf. Darüber gehen Servernamen und Dateipfade,
  keine Passwörter.
- Als Add-on sieht RustRack aus wie Rusty-Files: Modus, Farben, Akzent, Schrift, Textgröße, Sprache und Material kommen aus
  dessen `look.json`, auch im eigenen Fenster. Die eigenen Einstellungen dazu sind dann ausgeblendet.
- Beim Entfernen in Rusty-Files nimmt `--uninstall` die Einträge in KI-Programmen heraus, die auf das Add-on zeigen.
  Server-Liste und gespeicherte Passwörter bleiben.
- Endet Rusty-Files, endet das eingebettete RustRack mit. Läuft noch eine Übertragung, bleibt es als eigenes Fenster offen.
- Als Add-on wird RustRack von Rusty-Files aktualisiert, die eigene Update-Suche ist dann aus.

## Updates veröffentlichen

`tools\release.ps1 -Repo besitzer/name` trägt das Repo ein und legt den Signierschlüssel an. `tools\release.ps1 -Publish`
lädt einen Tag hoch, GitHub baut daraus die Zips (`.github/workflows/release.yml`), und das Skript unterschreibt die Datei für
die eingebaute Update-Suche. Der geheime Schlüssel liegt außerhalb des Projekts und gehört gesichert.

## Dateien

Server-Liste und Einstellungen: `%APPDATA%\RustRack\` (`RUSTRACK_CONFIG_DIR`: anderer Ordner). Passwörter stehen nur im
Schlüsselbund des Betriebssystems.

## Lizenz

MIT, siehe [LICENSE](LICENSE). Der Glas-Effekt in `crates/rf-glass` und die Vorlage für die Einstellungen zum Aussehen stammen aus rustyfiles von Özer Güzel (gelenmedya), ebenfalls MIT.
Das Logo beruht auf dem Symbol „server“ von [Lucide](https://lucide.dev) (ISC).
