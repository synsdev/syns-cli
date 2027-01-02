# An image of the matrix with the users it installs as: `free` has passwordless sudo, `plain` has none, the sudo of
# `typed` needs a password, and that of `one` allows one other command.
ARG BASE
FROM $BASE
RUN if command -v apt-get; then apt-get update && apt-get install -y busybox ca-certificates curl sudo wget; \
    else command -v curl || dnf install -y curl; dnf install -y findutils shadow-utils sudo tar util-linux wget; fi
RUN for u in free plain typed one; do useradd -m -s /bin/bash $u && echo $u:pw | chpasswd || exit 1; done; \
    { echo 'free ALL=(ALL) NOPASSWD: ALL'; echo 'typed ALL=(ALL) ALL'; echo 'one ALL=(ALL) NOPASSWD: /usr/bin/id'; \
      echo 'Defaults:typed timestamp_type=global'; } >/etc/sudoers.d/matrix
