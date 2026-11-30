-- A VM boots on a host file, now refused below `privileged` outside
-- `[server.admission] allowed_image_paths`. Namespaces already running a VM and
-- following the server default (no level of their own) are pinned to
-- `privileged`, so the upgrade does not stop them, for the operator to review.
-- A namespace whose level was set on purpose keeps it. Deployments made before
-- namespaces were stored may live in a namespace without a row, which is
-- created for the occasion.
CREATE TEMP TABLE running_vms AS
SELECT DISTINCT namespace AS name
FROM deployment
WHERE status NOT IN ('deleted', 'completed', 'failed')
  AND runtime IN ('cloud-hypervisor', 'firecracker');

INSERT OR IGNORE INTO namespace (id, created_at, updated_at, name)
SELECT
    lower(
        substr(h, 1, 8) || '-' || substr(h, 9, 4) || '-4' || substr(h, 14, 3) || '-a'
        || substr(h, 18, 3) || '-' || substr(h, 21, 12)
    ),
    datetime('now'),
    NULL,
    name
FROM (SELECT hex(randomblob(16)) AS h, name FROM running_vms);

UPDATE namespace SET security_level = 'privileged'
WHERE name IN (SELECT name FROM running_vms)
  AND security_level IS NULL;

DROP TABLE running_vms;
