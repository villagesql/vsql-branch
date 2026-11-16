# Switches the worker off, uninstalls the extension, and drops the registry.
--disable_query_log
SET GLOBAL vsql_branch.worker_enabled = OFF;
UNINSTALL EXTENSION vsql_branch;
DROP DATABASE vsql_branches;
--enable_query_log
