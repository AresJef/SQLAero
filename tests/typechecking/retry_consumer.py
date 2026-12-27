"""Consumer inference is checked from calls, not manually annotated results."""
from typing import assert_type
from sqlaero.errors import MySQLErrorCode
from sqlaero.retry import Retry, RetryRule
from .retry_provider import exception_types, get_count, rule

codes = [MySQLErrorCode.ER_NON_UNIQ_ERROR]
assert_type(RetryRule(error_codes=codes), RetryRule)
assert_type(Retry(rule, RetryRule(error_types=exception_types, error_codes=codes)), Retry)

assert_type(get_count(7), int)
assert_type(get_count(7, strict=False), int)
