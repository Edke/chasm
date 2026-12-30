ALTER TABLE device_bases ADD COLUMN platform TEXT NOT NULL DEFAULT 'ios';
ALTER TABLE devices ADD COLUMN platform TEXT NOT NULL DEFAULT 'ios';
ALTER TABLE device_trash ADD COLUMN platform TEXT NOT NULL DEFAULT 'ios';
ALTER TABLE device_copies ADD COLUMN platform TEXT NOT NULL DEFAULT 'ios';

-- System and profile names are local to a platform.
ALTER TABLE device_costs RENAME TO ios_device_costs;
CREATE TABLE device_costs (
    host TEXT NOT NULL,
    system TEXT NOT NULL,
    profile TEXT NOT NULL,
    bytes INTEGER NOT NULL,
    platform TEXT NOT NULL DEFAULT 'ios',
    PRIMARY KEY (host, platform, system, profile)
);
INSERT INTO device_costs (host, system, profile, bytes)
    SELECT host, system, profile, bytes FROM ios_device_costs;
DROP TABLE ios_device_costs;
