# A secret mount: read during the build, in no layer.
FROM alpine:3.22@sha256:49340b346798875b5592e5d420241f2f9cfba5f47e62ebb1446a1b34734e898f
RUN --mount=type=secret,id=token,required=true cat /run/secrets/token > /dev/null && echo ok > /ok
