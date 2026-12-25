<?php

use Illuminate\Support\Facades\Route;

// A compiled view and a file session: both write under storage/. The extensions are Laravel's
// defaults, each from its own layer or the php layer.
Route::get('/', fn () => view('home', [
    'visits' => tap(session('visits', 0) + 1, fn ($n) => session(['visits' => $n])),
    'loaded' => collect(['bcmath', 'intl', 'pdo_mysql', 'pdo_pgsql', 'redis', 'Zend OPcache'])
        ->filter(fn ($e) => extension_loaded($e)),
    'date' => (new IntlDateFormatter('pt_BR', IntlDateFormatter::LONG, IntlDateFormatter::NONE, 'UTC'))->format(0),
]));
