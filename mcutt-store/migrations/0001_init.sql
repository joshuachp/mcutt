-- PUBLISH and PUBREL packets that are not acknowledged.
CREATE TABLE packets (
    pkid INTEGER NOT NULL PRIMARY KEY CHECK (pkid BETWEEN 1 AND 65535),
    -- Position in the order the packets were sent.
    seq INTEGER NOT NULL,
    -- 0: PUBLISH never sent, 1: PUBLISH sent, 2: PUBREL sent.
    kind INTEGER NOT NULL CHECK (kind IN (0, 1, 2)),
    -- The message, it's not needed for a PUBREL.
    qos INTEGER CHECK (qos IN (1, 2)),
    retain INTEGER CHECK (retain IN (0, 1)),
    topic TEXT,
    payload BLOB,
    CHECK ((kind = 2) = (qos IS NULL)),
    CHECK ((kind = 2) = (retain IS NULL)),
    CHECK ((kind = 2) = (topic IS NULL)),
    CHECK ((kind = 2) = (payload IS NULL))
) STRICT;

-- Identifiers of the PUBLISH with QoS 2 received, and not released by a PUBREL.
CREATE TABLE received (
    pkid INTEGER NOT NULL PRIMARY KEY CHECK (pkid BETWEEN 1 AND 65535)
) STRICT;

-- Client id of the Session the packets belong to, there is at most one.
CREATE TABLE session (
    id INTEGER NOT NULL PRIMARY KEY CHECK (id = 1),
    client_id TEXT NOT NULL
) STRICT;
