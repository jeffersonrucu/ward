# Test SSH server with `sudo` that asks for a password, for `ward ssh --sudo`
# (dev/tests/ssh-sudo-e2e.sh). Only fake credentials, generated per run in .dev/ and
# mounted read-only at /run/ward/.
FROM alpine:3.22@sha256:49340b346798875b5592e5d420241f2f9cfba5f47e62ebb1446a1b34734e898f
RUN apk add --no-cache openssh-server sudo \
    && rm -f /etc/ssh/ssh_host_* \
    && adduser -D -s /bin/sh deploy \
    && adduser -D -s /bin/sh ops \
    && adduser -D -s /bin/sh nopass
COPY entrypoint.sh /usr/local/bin/ward-ssh-sudo-entrada
RUN chmod 0755 /usr/local/bin/ward-ssh-sudo-entrada
EXPOSE 22
ENTRYPOINT ["/usr/local/bin/ward-ssh-sudo-entrada"]
