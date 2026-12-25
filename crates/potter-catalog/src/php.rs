//! What the catalog holds of the PHP stack. A base that asks for more (another PHP line, an
//! extension without a layer, RoadRunner) is built on the official PHP image instead, whole:
//! `stopgap.rs` in potter-exec.

use potter_plan::CatalogRef;

use crate::resolve::{PHP_EXT_PREFIX, is_php_only};

/// The catalog's PHP line.
pub const PHP_LINE: &str = "8.4";

/// The PHP-only layers, each a recipe under `catalog/`.
pub const PHP_LAYERS: &[&str] = &[
    "php",
    "php-fpm",
    "composer",
    "nginx",
    "php-ext-gd",
    "php-ext-intl",
    "php-ext-redis",
];

/// Extensions in the php layer that detected plans name as layers of their own.
pub const BUNDLED: &[&str] = &[
    "apcu",
    "bcmath",
    "bz2",
    "calendar",
    "exif",
    "ffi",
    "ftp",
    "gettext",
    "gmp",
    "igbinary",
    "ldap",
    "mysqli",
    "opcache",
    "pcntl",
    "pdo_mysql",
    "pdo_pgsql",
    "pgsql",
    "random",
    "shmop",
    "soap",
    "sockets",
    "sysvmsg",
    "sysvsem",
    "sysvshm",
    "xsl",
    "zip",
];

fn bundled(r: &CatalogRef) -> bool {
    r.name
        .strip_prefix(PHP_EXT_PREFIX)
        .is_some_and(|e| BUNDLED.contains(&e))
}

fn missing(r: &CatalogRef) -> bool {
    let line = r.name == "php" || r.name.starts_with("php-");
    is_php_only(&r.name)
        && (!(PHP_LAYERS.contains(&r.name.as_str()) || bundled(r))
            || (line && r.version.as_deref().is_some_and(|v| v != PHP_LINE)))
}

/// The refs of `layers` the catalog does not hold, among the PHP-only ones.
pub fn php_missing(layers: &[CatalogRef]) -> Vec<&CatalogRef> {
    layers.iter().filter(|r| missing(r)).collect()
}

/// `layers` as the catalog's index names them: without the extensions the php layer holds.
pub fn without_bundled(layers: &[CatalogRef]) -> Vec<CatalogRef> {
    layers.iter().filter(|r| !bundled(r)).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refs(list: &[(&str, Option<&str>)]) -> Vec<CatalogRef> {
        list.iter().map(|(n, v)| CatalogRef::new(n, *v)).collect()
    }

    #[test]
    fn a_laravel_base_is_in_the_catalog() {
        let r = refs(&[
            ("os-min", None),
            ("php", Some("8.4")),
            ("php-fpm", Some("8.4")),
            ("php-ext-bcmath", Some("8.4")),
            ("php-ext-intl", Some("8.4")),
            ("nginx", None),
            ("node", Some("26")),
        ]);
        assert!(php_missing(&r).is_empty());
        let names: Vec<String> = without_bundled(&r).iter().map(|r| r.name.clone()).collect();
        assert_eq!(names, ["os-min", "php", "php-fpm", "php-ext-intl", "nginx", "node"]);
    }

    #[test]
    fn other_lines_extensions_and_servers_are_not() {
        for one in [
            ("php", Some("8.3")),
            ("php-ext-bcmath", Some("8.3")),
            ("php-ext-swoole", Some("8.4")),
            ("roadrunner", None),
            ("frankenphp", None),
        ] {
            assert_eq!(php_missing(&refs(&[("os-min", None), one])).len(), 1, "{one:?}");
        }
    }
}
