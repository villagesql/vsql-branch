# Installs vsql_branch, switches its worker on, and waits until the worker has
# loaded the branch registry. Until then every branch function reports that
# the worker is not running.
--disable_query_log
INSTALL EXTENSION vsql_branch;
SET GLOBAL vsql_branch.worker_enabled = ON;
--disable_result_log
let $ready = 0;
let $tries = 300;
while (!$ready)
{
  error 0,3200;
  SELECT vsql_branch.list_branches(NULL);
  if (!$mysql_errno)
  {
    let $ready = 1;
  }
  if (!$ready)
  {
    dec $tries;
    if (!$tries)
    {
      die the vsql_branch worker did not start;
    }
    sleep 0.1;
  }
}
--enable_result_log
--enable_query_log
