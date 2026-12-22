"""Synchronous and asyncio retry policies with preserved callable signatures."""
from collections.abc import Callable, Coroutine
from typing import Any, ParamSpec, Protocol, TypeVar, overload
from ._sqlaero import Retry as Retry, RetryAttempt as RetryAttempt, RetryRule as RetryRule

__all__: list[str] = ['retry', 'Retry', 'RetryRule', 'RetryAttempt']

P = ParamSpec('P')
R = TypeVar('R')


class _RetryDecorator(Protocol):
    @overload
    def __call__(self, function: Callable[P, Coroutine[Any, Any, R]], /) -> Callable[P, Coroutine[Any, Any, R]]: ...
    @overload
    def __call__(self, function: Callable[P, R], /) -> Callable[P, R]: ...

def retry(*rules: RetryRule, max_attempts: int | None = 3,
          wait_interval: int | float = 1.0, wait_multiplier: int | float = 1.0,
          max_wait_interval: int | float = 10.0, wait_jitter: bool = False
          ) -> _RetryDecorator:
    """Retry the entire explicit call; final errors propagate without history.

    Rules are AND internally/OR externally. Attempts include the first; None
    is unlimited. Delays are bounded, permit zero and support optional jitter.
    No SQL replay, reconnection or transaction-safety inference is performed.
    """
    ...
