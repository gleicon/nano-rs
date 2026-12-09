<?php
// SQLite via the sqlite-database-integration drop-in: the DB lives in a file, not
// MySQL. The overlay root is read-only, so the DB must go to a writable path.
define('DB_DIR', '/tmp/wpdb/');
define('DB_FILE', 'wp.sqlite');
// The SQLite driver still requires the standard DB_* names to be defined (it
// emulates MySQL's information_schema); the connection values are unused.
define('DB_NAME', 'wordpress');
define('DB_USER', 'wp');
define('DB_PASSWORD', 'wp');
define('DB_HOST', 'localhost');
define('DB_CHARSET', 'utf8');
define('DB_COLLATE', '');
define('AUTH_KEY','a'); define('SECURE_AUTH_KEY','b'); define('LOGGED_IN_KEY','c'); define('NONCE_KEY','d');
define('AUTH_SALT','e'); define('SECURE_AUTH_SALT','f'); define('LOGGED_IN_SALT','g'); define('NONCE_SALT','h');
$table_prefix = 'wp_';
define('WP_DEBUG', false);
if ( ! defined( 'ABSPATH' ) ) define( 'ABSPATH', __DIR__ . '/' );
require_once ABSPATH . 'wp-settings.php';
