"""Public error-code identities, declared once in errors.pyi."""
from .errors import SQLAeroErrorCode as SQLAeroErrorCode, MySQLErrorCode as MySQLErrorCode

__all__: list[str] = ['MySQLErrorCode', 'SQLAeroErrorCode']
