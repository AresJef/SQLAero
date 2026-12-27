"""Explicit outer retry policies. SQL execution never retries implicitly.

Rules are AND within one rule and OR across rules. Only the current primary
exception matches. The caller owns replay safety, fresh connections and all
external side effects. A matching code does not establish transaction safety.
Attempts support one entry with either context manager protocol, independently
of how they were yielded. Trying to pickle RetryRule, Retry or RetryAttempt
raises TypeError.
"""

from collections.abc import Callable
from typing import ParamSpec, TypeVar
from ._sqlaero import Retry as Retry, RetryAttempt as RetryAttempt, RetryRule as RetryRule

__all__: list[str] = ['retry', 'Retry', 'RetryRule', 'RetryAttempt']

P = ParamSpec('P')
R = TypeVar('R')

def retry(
    rule: RetryRule, /, *rules: RetryRule,
    max_attempts: int | None = 3,
    wait_interval: int | float = 1.0,
    wait_multiplier: int | float = 1.0,
    max_wait_interval: int | float = 10.0,
    wait_jitter: bool = False,
) -> Callable[[Callable[P, R]], Callable[P, R]]:
    """Retry an entire decorated call with its original parameters/return type.

    At least one explicit rule is required. max_attempts includes the first.
    None is unlimited. Waiting accepts finite nonnegative seconds (including
    zero), uses a multiplier >= 1 and always has a finite cap. Jitter samples
    zero through the capped base. Configuration is validated once here. Each
    invocation gets independent native state. Final/unmatched/control-flow
    exceptions propagate unchanged, without accumulated retry notes/history.

    Async backoff uses asyncio.sleep and propagates cancellation. Rust methods
    return awaitables but inspect.iscoroutinefunction returns False for them.
    Wrap the awaited operation in an async def function before applying @retry.
    Only repeat work that is safe even if the previous outcome is unknown.

    Raises:
        TypeError: A rule or setting has the wrong type or the decorated object is not callable.
        ValueError: No rule was supplied or a setting is out of range.
    """
    ...
