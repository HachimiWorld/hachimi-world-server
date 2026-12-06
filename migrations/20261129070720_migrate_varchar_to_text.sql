-- Migrate all legacy VARCHAR columns to TEXT.

ALTER TABLE users
    ALTER COLUMN username TYPE TEXT,
    ALTER COLUMN email TYPE TEXT,
    ALTER COLUMN password_hash TYPE TEXT,
    ALTER COLUMN avatar_url TYPE TEXT;

ALTER TABLE refresh_tokens
    ALTER COLUMN token_id TYPE TEXT,
    ALTER COLUMN token_value TYPE TEXT,
    ALTER COLUMN device_info TYPE TEXT,
    ALTER COLUMN ip_address TYPE TEXT;

ALTER TABLE songs
    ALTER COLUMN display_id TYPE TEXT,
    ALTER COLUMN title TYPE TEXT,
    ALTER COLUMN subtitle TYPE TEXT,
    ALTER COLUMN description TYPE TEXT,
    ALTER COLUMN artist TYPE TEXT,
    ALTER COLUMN file_url TYPE TEXT,
    ALTER COLUMN cover_art_url TYPE TEXT;

ALTER TABLE song_origin_info
    ALTER COLUMN origin_title TYPE TEXT,
    ALTER COLUMN origin_artist TYPE TEXT,
    ALTER COLUMN origin_url TYPE TEXT;

ALTER TABLE song_production_crew
    ALTER COLUMN role TYPE TEXT,
    ALTER COLUMN person_name TYPE TEXT;

ALTER TABLE song_external_links
    ALTER COLUMN platform TYPE TEXT,
    ALTER COLUMN url TYPE TEXT;

ALTER TABLE song_tags
    ALTER COLUMN name TYPE TEXT;

ALTER TABLE playlists
    ALTER COLUMN name TYPE TEXT;

ALTER TABLE song_publishing_review
    ALTER COLUMN song_display_id TYPE TEXT;

ALTER TABLE version
    ALTER COLUMN version_name TYPE TEXT,
    ALTER COLUMN variant TYPE TEXT;

ALTER TABLE creators
    ALTER COLUMN jmid_prefix TYPE TEXT;
