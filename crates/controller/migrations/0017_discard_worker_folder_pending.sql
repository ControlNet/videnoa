-- A discarded task still has a task folder on its Worker. History retention
-- keeps the task until that folder is deleted, so no folder is left behind
-- without a record pointing at it.
ALTER TABLE tasks ADD COLUMN discarded_worker_folder_pending INTEGER NOT NULL DEFAULT 0
    CHECK (discarded_worker_folder_pending IN (0, 1));
