# WordPress on SQLite in a single arm64 image: php-cli + WordPress core + the
# official sqlite-database-integration drop-in. One process, no MySQL, no second
# container — the shape a nano wasm-vm guest wants (one rootfs, one server).
#
# Build (arm64): docker build --load --platform linux/arm64 -t wp-sqlite:arm64 .
# Then turn it into a distro erofs: scripts/build-distro-erofs.sh wp-sqlite:arm64 wpsqlite wpsqlite.erofs
FROM php:8.3-cli
# libsqlite3-dev: build pdo_sqlite. mysqli: wpdb references mysqli_* symbols even
# on the SQLite driver (its error paths), so the extension must be present.
# busybox-static is injected by build-distro-erofs.sh when absent, so it is not
# required here.
RUN apt-get update \
 && apt-get install -y --no-install-recommends libsqlite3-dev curl ca-certificates unzip \
 && docker-php-ext-install pdo_sqlite mysqli >/dev/null \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /var/www/html
RUN curl -fsSL https://wordpress.org/latest.tar.gz | tar -xz --strip-components=1
RUN curl -fsSL https://downloads.wordpress.org/plugin/sqlite-database-integration.zip -o /tmp/p.zip \
 && unzip -q /tmp/p.zip -d wp-content/plugins/ \
 && cp wp-content/plugins/sqlite-database-integration/db.copy wp-content/db.php \
 && sed -i "s#{SQLITE_IMPLEMENTATION_FOLDER_PATH}#/var/www/html/wp-content/plugins/sqlite-database-integration#g; s#{SQLITE_PLUGIN}#sqlite-database-integration/load.php#g" wp-content/db.php
COPY wp-config.php /var/www/html/wp-config.php
