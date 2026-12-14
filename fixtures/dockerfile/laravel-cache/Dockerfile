# Composer installs in its own stage with a cache mount; the PHP image runs the result.
FROM composer:2@sha256:5b2137f112f939a92788ceb5e55f54859d9dbf467a44037cf7760bdda949f365 AS vendor
WORKDIR /app
COPY composer.json composer.lock ./
RUN --mount=type=cache,target=/tmp/cache composer install --no-dev --no-scripts --no-interaction --no-progress

FROM php:8.4-cli@sha256:150f2510d8d74a01a9dffa2fcaf1ec59050b9b8d6cf5c29ffa32b668f4fa0f01
WORKDIR /var/www
COPY --from=vendor --chown=www-data:www-data /app /var/www
COPY --chown=www-data:www-data public ./public
EXPOSE 8000
CMD ["php", "-S", "0.0.0.0:8000", "-t", "public"]
