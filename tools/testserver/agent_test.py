"""Prüft den installierten Agent im Testcontainer über die Brücke, als verschiedene Linux-User.
Admin ist alex (hat den Agent installiert). Aufruf: agent_test.py <container>"""
import json, queue, subprocess, sys, threading

BOX = sys.argv[1]
BRIDGE = ["/usr/local/bin/rustrack-agent", "bridge"]

def ex(*a, user="root", inp=None):
    return subprocess.run(["docker", "exec", "-i", "-u", user, BOX, *a], input=inp, capture_output=True, timeout=120)

def sh(cmd, user="root"):
    return ex("sh", "-c", cmd, user=user).stdout.decode().strip()

class Agent:
    def __init__(self, user, hello=True):
        self.p = subprocess.Popen(["docker", "exec", "-i", "-u", user, BOX, *BRIDGE], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        self.lines, self.id = queue.Queue(), 0
        threading.Thread(target=self.read, daemon=True).start()
        self.hello = self.ask({"hello": {"protocol": 3}}) if hello else None

    def read(self):
        for l in self.p.stdout:
            try:
                self.lines.put(json.loads(l))
            except ValueError:  # nach screen_open folgen Bilddaten statt JSON
                break
        self.lines.put(None)

    def raw(self, data):
        self.p.stdin.write(data)
        self.p.stdin.flush()

    def next(self):
        return self.lines.get(timeout=90)

    def ask(self, op):
        """(Antwort, None) oder (None, Fehlertext)"""
        self.id += 1
        self.raw(json.dumps({"id": self.id, "op": op}).encode() + b"\n")
        while (m := self.next()) is not None:
            if m.get("answer", {}).get("id") == self.id:
                r = m["answer"]["result"]
                return r.get("Ok"), r.get("Err")
        return None, "Verbindung beendet"

class Konsole:
    """Konsole eines Dienstes: nach zwei JSON-Antworten rohe Ausgabe"""
    def __init__(self, user, unit):
        self.p = subprocess.Popen(["docker", "exec", "-i", "-u", user, BOX, *BRIDGE], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        for i, op in enumerate([{"hello": {"protocol": 3}}, {"console_open": {"unit": unit}}]):
            self.p.stdin.write(json.dumps({"id": i, "op": op}).encode() + b"\n")
            self.p.stdin.flush()
            r = json.loads(self.p.stdout.readline())["answer"]["result"]
        self.ok, self.err = r.get("Ok"), r.get("Err")
        self.out, self.new, self.ended = b"", threading.Condition(), False
        threading.Thread(target=self.read, daemon=True).start()

    def read(self):
        while True:
            d = self.p.stdout.read1(65536) if self.ok else b""
            with self.new:
                self.out += d
                self.ended = not d
                self.new.notify_all()
            if not d:
                return

    def send(self, data, kind=0):
        self.p.stdin.write(bytes([kind]) + len(data).to_bytes(2, "big") + data)
        self.p.stdin.flush()

    def sees(self, text, seconds=15):
        with self.new:
            return self.new.wait_for(lambda: text.encode() in self.out, seconds)

    def ends(self, seconds=15):
        with self.new:
            return self.new.wait_for(lambda: self.ended, seconds)

def start(user):
    pid = int(sh("sleep 900 >/dev/null 2>&1 & echo $!", user))
    stat = ex("cat", f"/proc/{pid}/stat").stdout.decode()
    return pid, int(stat[stat.rindex(")") + 1:].split()[19])

alive = lambda pid: ex("sh", "-c", f"grep -q '^State:.[^Z]' /proc/{pid}/status").returncode == 0
sig = lambda p: {"signal": {"pid": p[0], "start": p[1], "signal": "kill"}}
fails = 0
def check(name, ok, info=""):
    global fails
    fails += not ok
    print("ok  " if ok else "FAIL", name, "" if ok else info, flush=True)

def account(name, role="viewer", rights=None, locked=False, password=None):
    return {"save_account": {"account": {"name": name, "role": role, "rights": rights or {}, "locked": locked}, "password": password}}

admin = Agent("alex")
me = admin.hello[0]["hello"]
check("wer installiert, ist der erste Admin", me["user"] == "alex" and me["role"] == "admin" and me["rights"]["accounts"], me)

root = Agent("root"); check("root ist ohne Account Admin", root.hello[0]["hello"]["role"] == "admin", root.hello)

# --- ohne Account
g = Agent("gast")
check("Linux-User ohne Account kommt nicht hinein", g.hello[0] is None and "keinen RustRack-Account" in g.hello[1], g.hello)
check("auch die nächste Anfrage nicht", g.ask("services")[0] is None)

# --- Betrachter
r = admin.ask(account("gast")); check("vorhandenen User übernehmen", r == ("done", None), r)
g = Agent("gast")
check("Betrachter sieht Dienste", any(s["unit"] == "ssh.service" and s["active"] == "active" for s in g.ask("services")[0]["services"]))
p_gast, p_root = start("gast"), start("root")
for name, op in [("Prozess beenden", sig(p_gast)), ("Dienst stoppen", {"service_action": {"unit": "ssh.service", "action": "stop"}}),
                 ("Accounts lesen", "accounts"), ("Protokoll lesen", "audit"), ("sich zum Admin machen", account("gast", "admin")),
                 ("Dienst anlegen", {"save_service": {"spec": {"name": "x", "description": "", "command": "id", "folder": "", "user": "gast", "restart": False, "autostart": False}}}),
                 ("Bildschirm einrichten", "screen_setup"), ("Bildschirm öffnen", "screen_open"), ("sudo", {"sudo_run": {"path": "/bin/ls"}})]:
    r = g.ask(op); check(f"Betrachter darf nicht: {name}", r[0] is None and r[1], r)
r = g.ask({"logs": {"unit": "ssh.service"}}); check("Betrachter liest Protokolle von Diensten", r[0] and "sshd" in r[0]["text"], r)
r = g.ask({"logs": {"unit": "rustrack-agent.service"}}); check("aber nicht das des Agents mit allen Aktionen", r[0] is None, r)
r = admin.ask({"logs": {"unit": "rustrack-agent.service"}}); check("auch nicht der Admin", r[0] is None and "root" in r[1], r)
r = root.ask({"logs": {"unit": "rustrack-agent.service"}}); check("root schon, aber ohne die Aktionen", r[0] and "bereit auf" in r[0]["text"] and "AUDIT" not in r[0]["text"], r)
check("der Prozess lebt noch", alive(p_gast[0]))
check("Betrachter bekommt die eingeschränkte Shell", sh("getent passwd gast | cut -d: -f7") == "/usr/local/bin/rustrack-agent")
r = ex("su", "gast", "-c", "id"); check("diese Shell führt nichts aus", r.returncode != 0 and b"uid" not in r.stdout, r)
r = ex("su", "gast", "-c", "/usr/lib/openssh/sftp-server", inp=b""); check("Betrachter bekommt kein SFTP", r.returncode == 1, r)

# --- eigene Rolle: ein Dienst, Prozesse, ein Ordner, sudo
sh("mkdir -p /srv/spiel/unter /srv/geheim /opt/skripte /opt/offen; chmod 750 /srv/spiel /srv/geheim; echo hallo > /srv/spiel/unter/a.txt; chmod 600 /srv/spiel/unter/a.txt;"
   "printf '#!/bin/sh\\nid -u; echo fertig\\n' > /opt/skripte/gut.sh; printf '#!/bin/sh\\nexit 3\\n' > /opt/skripte/kaputt.sh; cp /opt/skripte/gut.sh /opt/skripte/gut.py; cp /opt/skripte/gut.sh /opt/offen/; chmod 755 /opt/skripte/*; chmod 777 /opt/offen /opt/offen/gut.sh")
rights = {"kill": True, "services": {"only": ["rustrack-app-spiel"]}, "files": True, "folders": [{"path": "/srv/spiel", "write": True}],
          "sudo": [{"path": "/opt/skripte", "rule": {"extensions": ["sh"]}}, {"path": "/opt/offen", "rule": "all"}]}
r = admin.ask(account("gast", "custom", rights)); check("sudo-Rechte vergibt ein Admin nicht", r[0] is None and "root" in r[1], r)
r = root.ask(account("gast", "custom", rights)); check("eigene Rolle mit sudo speichert root", r == ("done", None), r)
for name, bad in [("sudo-Ordner zugleich beschreibbar", {"folders": [{"path": "/opt", "write": True}], "sudo": rights["sudo"]}),
                  ("Systemordner", {"folders": [{"path": "/etc/ssh", "write": True}]}), ("Wurzel", {"folders": [{"path": "/", "write": False}]}),
                  ("Pfad mit ..", {"folders": [{"path": "/srv/../etc", "write": True}]})]:
    r = root.ask(account("gast", "custom", bad)); check(f"Freigabe abgelehnt: {name}", r[0] is None and r[1], r)
r = sh("cat /srv/spiel/unter/a.txt; echo neu > /srv/spiel/b.txt && echo ok; ls /srv/geheim 2>&1", "gast")
check("Ordnerrecht wirkt, aber nur dort", "hallo" in r and "ok" in r and "denied" in r, r)
g = Agent("gast")
r = g.ask(sig(p_gast)); check("darf jetzt Prozesse beenden", r == ("done", None) and not alive(p_gast[0]), r)
r = g.ask(sig(p_root)); check("root-Prozess bleibt dem Admin vorbehalten", r[0] is None and alive(p_root[0]), r)
r = admin.ask(sig((p_root[0], p_root[1] + 1))); check("falsche Startzeit trifft niemanden", r[0] is None and alive(p_root[0]), r)
r = admin.ask(sig(p_root)); check("Admin beendet auch root-Prozesse", r == ("done", None) and not alive(p_root[0]), r)
r = admin.ask({"signal": {"pid": 1, "start": 0, "signal": "kill"}}); check("PID 1 ist geschützt", r[0] is None, r)
r = g.ask("sudo_files")[0]["files"]; check("sudo-Liste zeigt nur Freigegebenes", r == ["/opt/offen/gut.sh", "/opt/skripte/gut.sh", "/opt/skripte/kaputt.sh"], r)
r = g.ask({"sudo_run": {"path": "/opt/skripte/gut.sh"}}); check("sudo-Skript läuft als root", r[0] and r[0]["text"] == "0\nfertig\n", r)
r = g.ask({"sudo_run": {"path": "/opt/skripte/kaputt.sh"}}); check("Fehler des Skripts kommt an", r[0] is None and "Fehler" in r[1], r)
for name, path in [("andere Endung", "/opt/skripte/gut.py"), ("beschreibbarer Ordner", "/opt/offen/gut.sh"), ("Umweg mit ..", "/opt/skripte/../offen/gut.sh"), ("anderer Ordner", "/bin/ls")]:
    r = g.ask({"sudo_run": {"path": path}}); check(f"sudo abgelehnt: {name}", r[0] is None and r[1], r)
r = ex("su", "gast", "-c", "/usr/lib/openssh/sftp-server", inp=b""); check("SFTP ist jetzt erlaubt", r.returncode == 0, r)

# --- Dienste
spec = {"name": "spiel", "description": "Test 100%", "command": "echo \"start $HOME\" > /tmp/spiel.txt; exec sleep 7000", "folder": "/srv/spiel", "user": "gast", "restart": True, "autostart": True}
r = admin.ask({"save_service": {"spec": spec}}); check("Dienst unter einem User mit sudo-Ordnern legt nur root an", r[0] is None and "nur root" in r[1], r)
r = root.ask({"save_service": {"spec": spec}}); check("Dienst anlegen", r == ("done", None), r)
r = admin.ask({"service_spec": {"unit": "rustrack-app-spiel.service"}}); check("Dienst zum Bearbeiten lesen", r[0] == {"spec": spec}, r)
act = lambda who, a, u="rustrack-app-spiel.service": who.ask({"service_action": {"unit": u, "action": a}})
r = act(g, "start"); check("Freund startet seinen Spieleserver", r == ("done", None), r)
s = next(s for s in g.ask("services")[0]["services"] if s["unit"] == "rustrack-app-spiel.service")
check("er läuft als sein User, im Ordner, mit Autostart", s["active"] == "active" and s["file_state"] == "enabled" and sh("cat /tmp/spiel.txt") == "start /home/gast"
      and sh(f"stat -c %U /proc/{s['pid']}; readlink /proc/{s['pid']}/cwd") == "gast\n/srv/spiel", s)
sh(f"kill -9 {s['pid']}")
check("nach einem Absturz startet er neu", ex("sh", "-c", f"for i in $(seq 100); do p=$(systemctl show -p MainPID --value rustrack-app-spiel); [ $p != 0 ] && [ $p != {s['pid']} ] && exit 0; sleep 0.1; done; exit 1").returncode == 0)
r = act(g, "restart", "ssh.service"); check("andere Dienste bleiben gesperrt", r[0] is None, r)
r = act(g, "disable"); check("Autostart ändern braucht ein eigenes Recht", r[0] is None, r)

# --- Konsole eines Dienstes, z. B. eines Spieleservers
APP = "rustrack-app-konsole.service"
ex("sh", "-c", "cat > /opt/spiel.sh; chmod 755 /opt/spiel.sh", inp=b"""#!/bin/bash
trap 'sleep 1; echo gespeichert > /srv/spiel/stand; echo auf Wiedersehen; exit 0' TERM
tty; printf '\\033[32mbereit\\033[0m\\n'
while true; do read -r l && { [ "$l" = absturz ] && { echo kaputt; kill -9 $$; }; [ "$l" = size ] && stty size; echo "Befehl <$l>"; }; done
""")
kspec = {"name": "konsole", "description": "", "command": "/opt/spiel.sh; exit $?", "folder": "/srv/spiel", "user": "gast", "restart": True, "autostart": False}
root.ask({"save_service": {"spec": kspec}})
k = Konsole("alex", APP); check("gestoppter Dienst: klare Meldung", k.err == "Der Dienst läuft nicht.", k.err)
r = act(admin, "start", APP); check("Dienst mit Konsole startet", r == ("done", None), r)
k = Konsole("alex", APP); check("Admin öffnet die Konsole", k.ok == {"console": {"input": True}}, k.err)
check("der Befehl hat ein echtes Terminal", k.sees("/dev/pts/") and k.sees("bereit"), k.out)
k.send("weather clear grün\r".encode()); check("ein Befehl kommt an", k.sees("Befehl <weather clear grün>"), k.out)
k.send(bytes([0, 100, 0, 40]), 1); k.send(b"size\r"); check("die Fenstergröße auch", k.sees("40 100"), k.out)
z = Konsole("gast", APP); check("ohne Dienst-Recht keine Konsole", z.err and "Berechtigung" in z.err, z.err)
rights["services"] = {"only": ["rustrack-app-spiel", "rustrack-app-konsole"]}
admin.ask(account("gast", "custom", rights))
z = Konsole("gast", APP); check("ohne Befehls-Recht nur zusehen, mit Verlauf", z.ok == {"console": {"input": False}} and z.sees("weather clear"), z.out)
z.send(b"op gast\r"); k.send(b"danach\r")
check("dessen Eingaben kommen nicht an", z.sees("Befehl <danach>") and b"op gast" not in k.out, k.out)
rights["commands"] = True
admin.ask(account("gast", "custom", rights))
z.send(b"list\r"); check("das Recht wirkt sofort, beide sehen es", k.sees("Befehl <list>") and z.sees("Befehl <list>"), z.out)
j = admin.ask({"logs": {"unit": APP}})[0]["text"]
check("die Ausgabe steht lesbar im Protokoll", "Befehl <weather clear grün>" in j and "bereit\n" in j and "blob data" not in j and "\x1b" not in j, j[-1500:])
z.p.kill(); k.send(b"absturz\r")
check("nach einem Absturz kommt die letzte Zeile noch an", k.ends() and b"kaputt" in k.out, k.out)
wait_new = "for i in $(seq 150); do [ \"$(systemctl show -p NRestarts --value rustrack-app-konsole)\" -ge 1 ] && systemctl is-active -q rustrack-app-konsole && exit 0; sleep 0.1; done; exit 1"
check("und systemd startet ihn neu", ex("sh", "-c", wait_new).returncode == 0)
k = Konsole("alex", APP); check("die neue Konsole ist wieder da", k.sees("bereit"), k.err)
r = act(admin, "stop", APP)
check("beim Stoppen darf der Server noch speichern", r == ("done", None) and sh("cat /srv/spiel/stand") == "gespeichert" and k.ends() and "auf Wiedersehen" in k.out.decode(), (r, k.out))
check("Stoppen gilt nicht als Absturz", sh(f"systemctl is-failed {APP}") == "inactive", sh(f"systemctl status {APP}"))
act(admin, "start", APP); k = Konsole("alex", APP); k.sees("bereit")
sh("cd /run/rustrack-app-konsole && mv console.sock echt && ln -s /run/rustrack/agent.sock console.sock", "gast")
z = Konsole("alex", APP); check("ein untergeschobener Socket wird abgelehnt", z.ok is None, z.ok)
r = admin.ask({"delete_service": {"unit": APP}}); check("Dienst samt Konsole löschen", r == ("done", None) and k.ends(), r)
z = Konsole("alex", "ssh.service"); check("fremde Dienste haben keine Konsole", z.ok is None and "RustRack" in z.err, z.err)
r = admin.ask({"save_service": {"spec": {**kspec, "name": "wurzel", "user": "root"}}}); check("Dienste als root legt ein Admin nicht an", r[0] is None and "nur root" in r[1], r)
r = root.ask({"save_service": {"spec": {**kspec, "name": "wurzel", "user": "root"}}}); check("root schon", r == ("done", None), r)
act(admin, "start", "rustrack-app-wurzel.service")
rights["services"] = "all"; admin.ask(account("gast", "custom", rights))
z = Konsole("gast", "rustrack-app-wurzel.service"); check("in root-Dienste tippt kein Operator", z.ok == {"console": {"input": False}}, (z.ok, z.err))
for who, may in [("alex", False), ("root", True)]:
    y = Konsole(who, "rustrack-app-wurzel.service"); check(f"{who} in der Konsole eines root-Dienstes: {may}", y.ok == {"console": {"input": may}}, (y.ok, y.err)); y.p.kill()
z.p.kill(); admin.ask({"delete_service": {"unit": "rustrack-app-wurzel.service"}})
rights["services"] = {"only": ["rustrack-app-spiel"]}; admin.ask(account("gast", "custom", rights))

r = act(admin, "stop", "rustrack-agent.service"); check("der Agent hält sich nicht selbst an", r[0] is None, r)
r = act(admin, "stop", "x.service; reboot"); check("Befehl im Dienstnamen wird abgelehnt", r[0] is None, r)
r = admin.ask({"save_service": {"spec": {**spec, "name": "boese", "command": "x\nUser=root"}}}); check("Zeilenumbruch im Befehl wird abgelehnt", r[0] is None, r)
r = admin.ask({"delete_service": {"unit": "ssh.service"}}); check("fremde Dienste lassen sich nicht löschen", r[0] is None and sh("systemctl is-active ssh") == "active", r)
r = admin.ask(account("gast", "operator")); g = Agent("gast")
r = g.ask({"save_service": {"spec": {**spec, "name": "root", "user": "root"}}}); check("Operator legt keine Dienste für root an", r[0] is None and "Admin" in r[1], r)
r = g.ask({"save_service": {"spec": {**spec, "command": "id"}}}); check("eigenen Dienst darf er ändern", r == ("done", None), r)
check("Operator bekommt seine alte Shell zurück", sh("getent passwd gast | cut -d: -f7") == "/bin/bash")
check("entzogene Ordnerrechte sind weg", "denied" in sh("cat /srv/spiel/unter/a.txt 2>&1", "gast") and "gast" not in sh("getfacl -pR /srv 2>/dev/null | grep user:gast"), sh("getfacl -pR /srv"))
r = admin.ask({"delete_service": {"unit": "rustrack-app-spiel.service"}}); check("Dienst löschen", r == ("done", None) and "spiel" not in sh("ls /etc/systemd/system"), r)

# --- neuer Account, sperren, löschen
r = admin.ask(account("max", password="kurz")); check("kurzes Passwort wird abgelehnt", r[0] is None and sh("id max 2>&1").endswith("no such user"), r)
for n in ["root", "Max", "a b", "-x", "daemon"]:
    r = admin.ask(account(n, password="langgenug1")); check(f"Name „{n}“ geht nicht", r[0] is None, r)
r = admin.ask(account("max", "operator", password="langgenug1")); check("neuer Account legt den Linux-User an", r == ("done", None) and "max" in sh("id max"), r)
check("Passwort steht nur als Hash da", sh("getent shadow max").split(":")[1].startswith("$") and "langgenug1" not in sh("cat /var/lib/rustrack/*"))
m = Agent("max"); check("er ist Operator", m.hello[0]["hello"]["role"] == "operator", m.hello)
r = admin.ask(account("max", "operator", locked=True)); check("sperren", r == ("done", None), r)
r = m.ask("services"); check("eine Sperre wirkt sofort", r[0] is None, r)
r = admin.ask(account("alex", "viewer")); check("Admin entzieht sich die Verwaltung nicht selbst", r[0] is None, r)
r = admin.ask({"delete_account": {"name": "max", "with_user": True}}); check("Account samt User löschen", r == ("done", None) and sh("id max 2>&1").endswith("no such user"), r)

# --- Root-Rechte vergibt nur root
def role(name): return next((a["role"] for a in root.ask("accounts")[0]["accounts"]["accounts"] if a["name"] == name), None)
no = lambda name, r: check(f"Admin darf nicht: {name}", r[0] is None and "root" in r[1], r)
sh("useradd -m -s /bin/bash chef; echo chef:chef-1234 | chpasswd; usermod -aG sudo chef")
before = sh("getent shadow chef")
no("jemanden zum Admin machen", admin.ask(account("gast", "admin")))
no("neuen Admin anlegen", admin.ask(account("neu", "admin", password="langgenug1")))
check("dabei entsteht auch kein Linux-User", sh("id neu 2>&1").endswith("no such user"))
no("User mit sudo übernehmen", admin.ask(account("chef", "viewer", password="gekapert-1")))
check("dessen Passwort bleibt", sh("getent shadow chef") == before)
no("Dienst als User mit sudo", admin.ask({"save_service": {"spec": {**spec, "name": "umweg", "user": "chef"}}}))
no("Home eines Users mit sudo freigeben", admin.ask(account("gast", "custom", {"files": True, "folders": [{"path": "/home/chef", "write": True}]})))
no("Systemdaten freigeben", admin.ask(account("gast", "custom", {"files": True, "folders": [{"path": "/var/lib/dpkg", "write": True}]})))
r = root.ask(account("gast", "admin")); check("root macht jemanden zum Admin", r == ("done", None) and role("gast") == "admin", r)
no("anderem Admin das Passwort ändern", admin.ask(account("gast", "admin", password="gekapert-1")))
no("anderen Admin herabstufen", admin.ask(account("gast", "viewer")))
no("anderen Admin löschen", admin.ask({"delete_account": {"name": "gast", "with_user": False}}))
r = admin.ask(account("alex", "admin", password="test1234")); check("eigenes Passwort ändern geht", r == ("done", None), r)
r = root.ask(account("gast", "operator")); check("root nimmt die Admin-Rolle wieder weg", r == ("done", None) and role("gast") == "operator", r)
r = ex("/usr/local/bin/rustrack-agent", "make-admin", "gast", user="alex"); check("make-admin ohne sudo scheitert", r.returncode != 0 and role("gast") == "operator", r)
r = ex("/usr/local/bin/rustrack-agent", "make-admin", "gast"); check("make-admin als root geht", r.returncode == 0 and role("gast") == "admin" and Agent("gast").hello[0]["hello"]["role"] == "admin", r)
root.ask(account("gast", "operator"))
r = admin.ask(account("gast", "viewer")); check("übrige Accounts verwaltet der Admin weiter", r == ("done", None), r)

# --- Datenstand, Protokoll, Störungen
admin.ask({"watch": {"interval_ms": 500}})
s = admin.next()["snapshot"]; check("Datenstand kommt laufend", s["mem_total"] > 0 and admin.next()["snapshot"]["procs"], str(s)[:300])
r = admin.ask("audit"); check("Protokoll ist auch für Admins zu", r[0] is None and "root" in r[1], r)
meldung = lambda **k: {"report": {"action": "move", "paths": ["/srv/a", "/srv/b\nroot"], "more": 0, "to": "/srv/ziel", "error": None, **k}}
r = Agent("gast").ask(meldung()); check("ohne Recht auf Dateien keine Dateimeldung", r[0] is None, r)
r = admin.ask(meldung()); check("Dateiaktion melden", r == ("done", None), r)
r = admin.ask(meldung(action="download", to=None, error="abgebrochen")); check("gescheiterte Dateiaktion melden", r == ("done", None), r)
r = root.ask("audit")[0]["audit"]; check("root sieht, wer was mit Dateien gemacht hat", (r[0]["user"], r[0]["action"], r[0]["error"]) == ("alex", "Herunterladen: /srv/a, /srv/b\ufffdroot", "abgebrochen") and r[1]["action"] == "Verschieben: /srv/a, /srv/b\ufffdroot → /srv/ziel", r[:2])
check("höchstens 250 Einträge", len(r) <= 250, len(r))
suche = lambda kind, text, a=root: a.ask({"audit_search": {"kind": kind, "search": text}})
r2 = suche("file", "ZIEL")[0]["audit"]; check("Protokoll nach Art durchsuchen", len(r2) == 1 and r2[0]["kind"] == "file", r2)
check("Suche in anderer Art findet das nicht", suche("login", "ziel")[0]["audit"] == [])
r2 = suche("service", "In die Konsole von")[0]["audit"]; check("Eingaben in Dienst-Konsolen stehen im Protokoll", r2 and all(e["via"] == "RustRack" for e in r2), r2)
for name, op in [("suchen", {"audit_search": {"kind": None, "search": ""}}), ("Stand der Aufzeichnung", "recording"), ("Aufzeichnung schalten", {"set_recording": {"on": True}}),
                 ("auditd anhalten", {"service_action": {"unit": "auditd.service", "action": "stop"}})]:
    r2 = admin.ask(op); check(f"nur root: {name}", r2[0] is None and "nur root" in r2[1], r2)
check("Aufzeichnung ist von Haus aus aus", root.ask("recording")[0]["recording"] == {"on": False, "problem": None})
r2 = root.ask({"set_recording": {"on": True}}); check("im Container sagt die Aufzeichnung, dass es nicht geht", r2[0] is None and "Container" in r2[1], r2)
check("und bleibt aus", root.ask("recording")[0]["recording"]["on"] is False)
users = {(e["user"], e["error"] is None) for e in r}
check("Protokoll nennt User, Erfolg und Ablehnung", {("gast", True), ("gast", False), ("alex", True)} <= users and not any("langgenug1" in json.dumps(e) for e in r), users)
check("Protokoll und Accounts sind nur für root lesbar", sh("cat /var/lib/rustrack/accounts.json 2>&1", "gast").endswith("denied"))
x = Agent("gast", hello=False); r = x.ask("services"); check("ohne Begrüßung keine Auskunft", r[0] is None, r)
x.raw(b"kein json\n"); check("Unsinn beendet die Verbindung nicht", "Unbekannte" in x.next()["answer"]["result"]["Err"] and x.ask({"hello": {"protocol": 3}})[0])
x.raw(b"x" * 200_000 + b"\n"); check("überlange Zeile wird abgewiesen", x.next() is None)
check("danach läuft der Dienst weiter", Agent("gast").hello[0] is not None)

# --- Bildschirm
r = admin.ask("screen_setup"); check("Bildschirm einrichten", r == ("done", None), r)
r = admin.ask({"screen_power": {"on": True}}); check("Bildschirm starten", r == ("done", None), r)
v = Agent("alex"); r = v.ask("screen_open"); check("Bildschirm öffnen", r == ("done", None), r); v.p.kill()
check("VNC öffnet keinen Port", sh("cat /proc/net/tcp /proc/net/tcp6 | awk '$4==\"0A\"{print $2}' | grep -vi ':0016$'") == "", sh("cat /proc/net/tcp"))
check("andere User kommen nicht an den VNC-Socket", "denied" in sh("ls /run/rustrack-desktop 2>&1", "gast"))
admin.ask(account("gast", "custom", {"screen": "view"})); g = Agent("gast")
r = g.ask({"screen_power": {"on": False}}); check("wer nur zusieht, schaltet nicht ab", r[0] is None, r)

sh("cd /run/rustrack-desktop && mv vnc.sock echt && ln -s /run/rustrack/agent.sock vnc.sock", "rustrack-desktop")
v = Agent("alex"); r = v.ask("screen_open"); check("ein untergeschobener Bildschirm-Socket wird abgelehnt", r[0] is None and "fremdes Programm" in r[1], r); v.p.kill()

for a in (admin, root, g, m, x):
    a.p.kill()
ex("pkill", "sleep")
sys.exit(1 if fails else 0)
