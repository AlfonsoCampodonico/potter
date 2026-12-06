# Heredocs: a shell script, a python script, two files in one COPY, and <<- tab stripping.
FROM python:3.13-alpine@sha256:9ef1a599f863231c3d91e941389bfdc4a2d6070557243d54df1a4e57015b960e
ENV PYTHONDONTWRITEBYTECODE=1
RUN <<EOF
set -e
mkdir -p /srv/out
echo "first line" > /srv/out/shell.txt
echo "second line" >> /srv/out/shell.txt
EOF
RUN <<EOF python3
from pathlib import Path
Path("/srv/out/python.txt").write_text("written by python\n")
EOF
RUN <<-EOF
	echo "tabs stripped" > /srv/out/tabs.txt
	EOF
COPY <<a.conf <<b.conf /etc/app/
alpha = 1
a.conf
beta = 2
b.conf
COPY <<-EOF /etc/app/indented.conf
	indented = no
	EOF
