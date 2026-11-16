# Runs $call, a branch function that returns an operation, then waits for the
# operation to finish and prints its type, state and failure_message.
# The operation id changes on every run, so it is not printed.
--echo $call
--disable_query_log
eval SET @branch_call = $call;
let $op = `SELECT JSON_UNQUOTE(COALESCE(JSON_EXTRACT(@branch_call, '$.operation_id'), JSON_EXTRACT(@branch_call, '$.id')))`;
let $wait_condition = SELECT JSON_VALUE(vsql_branch.get_operation(JSON_OBJECT('operation_id', '$op')), '$.state') IN ('succeeded', 'failed');
--source include/wait_condition.inc
eval SET @branch_op = vsql_branch.get_operation(JSON_OBJECT('operation_id', '$op'));
SELECT JSON_VALUE(@branch_op, '$.type') AS type, JSON_VALUE(@branch_op, '$.state') AS state,
       JSON_VALUE(@branch_op, '$.failure_message') AS failure_message;
--enable_query_log
