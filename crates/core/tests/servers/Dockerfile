# One small Unix server with SSH and two FTP servers: pure-ftpd speaks MLSD, vsftpd only LIST.
# Debian does not let both be installed at once.
FROM debian:trixie-slim
ARG FTP=vsftpd
RUN apt-get update \
 && apt-get install -y --no-install-recommends openssh-server $FTP openssl \
 && rm -rf /var/lib/apt/lists/* \
 && useradd -m -s /bin/bash drive && echo 'drive:test' | chpasswd \
 && mkdir -p /run/sshd /run/vsftpd/empty /etc/ssl/private \
 && printf 'MaxSessions 20\nMaxStartups 100\nPerSourcePenalties no\nAllowTcpForwarding yes\nPasswordAuthentication yes\n' \
    > /etc/ssh/sshd_config.d/drive.conf \
 && openssl req -x509 -newkey rsa:2048 -nodes -days 3650 -subj /CN=ftp \
    -keyout /tmp/key -out /tmp/cert \
 && cat /tmp/key /tmp/cert > /etc/ssl/private/pure-ftpd.pem \
 && printf '%s\n' listen=YES listen_ipv6=NO local_enable=YES write_enable=YES \
    background=NO seccomp_sandbox=NO chmod_enable=YES local_umask=022 utf8_filesystem=YES \
    pasv_min_port=31010 pasv_max_port=31019 > /etc/vsftpd.conf
