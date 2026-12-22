# Wegwerf-Server zum Testen von RustRack: Debian mit systemd, SSH und sudo. Nur lokal verwenden (feste Testpasswörter).
FROM debian:stable-slim
RUN apt-get update && apt-get install -y --no-install-recommends systemd systemd-sysv dbus openssh-server sudo procps \
   acl tigervnc-standalone-server openbox xterm xfonts-base fonts-dejavu-core \
 && rm -rf /var/lib/apt/lists/* \
 && useradd -m -s /bin/bash alex && echo 'alex:test1234' | chpasswd && usermod -aG sudo alex \
 && useradd -m -s /bin/bash gast && echo 'gast:gast1234' | chpasswd \
 && systemctl enable ssh
STOPSIGNAL SIGRTMIN+3
CMD ["/sbin/init"]
