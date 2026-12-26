laravel {{ app()->version() }} as {{ posix_getuid() }}
visits {{ $visits }}
extensions {{ $loaded->implode(' ') }}
{{ $date }}
