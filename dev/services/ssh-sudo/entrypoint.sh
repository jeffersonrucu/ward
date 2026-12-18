#!/bin/sh
# Entrypoint of the `ward ssh --sudo` test server. Passwords come from /run/ward/ and go
# to chpasswd through standard input (never argv).
#   deploy: SSH password = sudo password (sudo asks for the user's own);
#   ops:    SSH password, but sudo asks for root's (`rootpw`), another password;
#   nopass:  NOPASSWD.
set -eu
secrets=/run/ward
ssh-keygen -q -t ed25519 -N '' -f /etc/ssh/ssh_host_ed25519_key
for u in deploy ops nopass; do
    printf '%s:%s\n' "$u" "$(cat "$secrets/senha-$u")" | chpasswd >/dev/null 2>&1
done
printf 'root:%s\n' "$(cat "$secrets/senha-root")" | chpasswd >/dev/null 2>&1
cat >/etc/sudoers.d/ward-teste <<'CONF'
Defaults lecture=never
Defaults:ops rootpw
deploy ALL=(ALL) ALL
ops ALL=(ALL) ALL
nopass ALL=(ALL) NOPASSWD: ALL
CONF
chmod 0440 /etc/sudoers.d/ward-teste
cat >/etc/ssh/sshd_config <<'CONF'
Port 22
HostKey /etc/ssh/ssh_host_ed25519_key
PermitRootLogin no
AllowUsers deploy ops nopass
PubkeyAuthentication no
PasswordAuthentication yes
KbdInteractiveAuthentication no
PerSourcePenalties no
UseDNS no
PrintMotd no
AllowTcpForwarding no
X11Forwarding no
CONF
exec /usr/sbin/sshd -D -e
