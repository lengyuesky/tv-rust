-- sources 的一行就是一个插件实例，保留旧订阅、影片、分集的全部主键。
ALTER TABLE sources ADD COLUMN plugin_id TEXT NOT NULL DEFAULT 'lunatv';
ALTER TABLE sources ADD COLUMN plugin_fields TEXT NOT NULL DEFAULT '{}';
CREATE INDEX sources_plugin ON sources(plugin_id, present, enabled);
ALTER TABLE episodes ADD COLUMN line_key TEXT NOT NULL DEFAULT '';
ALTER TABLE episodes ADD COLUMN external_id TEXT NOT NULL DEFAULT '';
ALTER TABLE episodes ADD COLUMN url_expires_at INTEGER;
ALTER TABLE fntv_playback_menus ADD COLUMN plugin_id TEXT NOT NULL DEFAULT 'fntv';

CREATE TABLE plugins (
    id TEXT PRIMARY KEY,
    enabled INTEGER NOT NULL DEFAULT 1 CHECK(enabled IN (0,1)),
    fault TEXT NOT NULL DEFAULT '',
    settings TEXT NOT NULL DEFAULT '{}'
);
DELETE FROM cache WHERE key LIKE 'search:%';
