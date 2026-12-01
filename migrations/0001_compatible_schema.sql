-- Additive schema: can run against a restored PostgreSQL database from Django.
CREATE TABLE IF NOT EXISTS bots (
 id BIGSERIAL PRIMARY KEY, name VARCHAR(100) NOT NULL, token VARCHAR(200) NOT NULL UNIQUE,
 description TEXT NOT NULL DEFAULT '', is_active BOOLEAN NOT NULL DEFAULT TRUE,
 created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE IF NOT EXISTS telegram_users (
 id BIGSERIAL PRIMARY KEY, telegram_id BIGINT NOT NULL UNIQUE,
 username VARCHAR(255), first_name VARCHAR(255), is_admin BOOLEAN NOT NULL DEFAULT FALSE,
 is_banned BOOLEAN NOT NULL DEFAULT FALSE, created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
 last_active TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE IF NOT EXISTS mail_accounts (
 id BIGSERIAL PRIMARY KEY, user_id BIGINT NOT NULL REFERENCES telegram_users(id) ON DELETE CASCADE,
 email VARCHAR(320) NOT NULL, refresh_token TEXT NOT NULL, client_id VARCHAR(255) NOT NULL,
 tenant_id VARCHAR(255) NOT NULL DEFAULT 'consumers', raw_input TEXT NOT NULL DEFAULT '',
 note TEXT NOT NULL DEFAULT '', added_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
ALTER TABLE mail_accounts ADD COLUMN IF NOT EXISTS raw_input TEXT NOT NULL DEFAULT '';
ALTER TABLE mail_accounts ADD COLUMN IF NOT EXISTS note TEXT NOT NULL DEFAULT '';
CREATE TABLE IF NOT EXISTS features (
 name VARCHAR(100) PRIMARY KEY, description TEXT NOT NULL DEFAULT '', enabled BOOLEAN NOT NULL DEFAULT TRUE
);
CREATE TABLE IF NOT EXISTS bot_features (
 id BIGSERIAL PRIMARY KEY, bot_id BIGINT NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
 feature_id VARCHAR(100) NOT NULL REFERENCES features(name) ON DELETE CASCADE,
 enabled BOOLEAN NOT NULL DEFAULT TRUE, CONSTRAINT uq_bot_feature UNIQUE(bot_id, feature_id)
);
CREATE TABLE IF NOT EXISTS user_permissions (
 id BIGSERIAL PRIMARY KEY, user_id BIGINT NOT NULL REFERENCES telegram_users(id) ON DELETE CASCADE,
 feature_id VARCHAR(100) NOT NULL REFERENCES features(name) ON DELETE CASCADE,
 allowed BOOLEAN NOT NULL DEFAULT TRUE, CONSTRAINT uq_user_feature UNIQUE(user_id, feature_id)
);
CREATE TABLE IF NOT EXISTS bot_settings (
 key VARCHAR(100) PRIMARY KEY, value TEXT NOT NULL DEFAULT '', category VARCHAR(50) NOT NULL DEFAULT 'general',
 description TEXT NOT NULL DEFAULT '', is_secret BOOLEAN NOT NULL DEFAULT FALSE
);
CREATE INDEX IF NOT EXISTS mail_accounts_user_id_id_idx ON mail_accounts(user_id, id);
-- Non-unique deliberately: preserve every old row and ID, including existing duplicates.
CREATE INDEX IF NOT EXISTS mail_accounts_user_email_idx ON mail_accounts(user_id, lower(email));
INSERT INTO features(name, description, enabled) VALUES ('readmail','Đọc mail Hotmail/Outlook',TRUE) ON CONFLICT DO NOTHING;
INSERT INTO bot_settings(key,value,category,description,is_secret) VALUES
 ('MAX_MAIL_WORKERS','16','mail','Số tác vụ mail đồng thời (khởi động lại để áp dụng)',FALSE),
 ('TOKEN_EXCHANGE_CONCURRENCY','4','mail','Số yêu cầu đổi token đồng thời (khởi động lại để áp dụng)',FALSE),
 ('BOT_CHECK_INTERVAL','10','general','Chu kỳ cập nhật danh sách bot, giây',FALSE),
 ('PUBLIC_BASE_URL','','general','URL HTTPS công khai',FALSE)
ON CONFLICT DO NOTHING;
