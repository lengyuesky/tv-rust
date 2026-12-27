-- 导入和刷新绑定同一个插件。空的旧订阅沿用旧版解析器，混合订阅保留原实例、暂停刷新。
ALTER TABLE subscriptions ADD COLUMN plugin_id TEXT NOT NULL DEFAULT '';
UPDATE subscriptions SET plugin_id = (
    SELECT CASE COUNT(DISTINCT s.plugin_id)
        WHEN 0 THEN 'lunatv'
        WHEN 1 THEN MIN(s.plugin_id)
        ELSE ''
    END FROM sources s WHERE s.subscription_id = subscriptions.id
        AND s.present = (SELECT MAX(present) FROM sources WHERE subscription_id = subscriptions.id)
);
