// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Tom F. (https://github.com/tomtom215/duckdb-behavioral)
//
// mdBook toolbar and content customization
//
// 1. Theme toggle: replaces multi-theme dropdown with light/dark switch
//    backed directly by <html class="..."> so first-visit OS dark mode
//    (prefers-color-scheme: dark) and external theme changes stay in sync.
// 2. Print override: calls window.print() instead of navigating to print.html.
// 3. Table wrappers: wraps tables in keyboard-scrollable containers for mobile.

(function () {
    'use strict';

    var LIGHT = 'light';
    var DARK = 'navy';
    var ALL_THEMES = ['light', 'rust', 'coal', 'navy', 'ayu'];
    var DARK_THEMES = ['navy', 'coal', 'ayu'];

    function isDark() {
        var cl = document.documentElement.classList;
        for (var i = 0; i < DARK_THEMES.length; i++) {
            if (cl.contains(DARK_THEMES[i])) return true;
        }
        return false;
    }

    function setTheme(theme, persist) {
        if (persist) {
            try {
                localStorage.setItem('mdbook-theme', theme);
            } catch (e) { /* localStorage unavailable (private browsing) */ }
        }
        ALL_THEMES.forEach(function (t) {
            document.documentElement.classList.remove(t);
        });
        document.documentElement.classList.add(theme);
    }

    function updateButton(btn) {
        var icon = btn.querySelector('i');
        if (!icon) return;

        var dark = isDark();
        icon.className = dark ? 'fa fa-sun-o' : 'fa fa-moon-o';
        btn.title = dark ? 'Switch to light mode' : 'Switch to dark mode';
        btn.setAttribute('aria-label', btn.title);
        btn.setAttribute('aria-checked', String(dark));
    }

    function setupThemeToggle() {
        var original = document.getElementById('theme-toggle');
        if (!original) return;

        // Clone to strip mdBook's built-in multi-theme popup listeners.
        var btn = original.cloneNode(true);
        original.parentNode.replaceChild(btn, original);

        // Normalize any unsupported stored theme (rust, coal, ayu) to light/navy
        // without clobbering a first-visit prefers-color-scheme: dark class.
        var cl = document.documentElement.classList;
        if (!cl.contains(LIGHT) && !cl.contains(DARK)) {
            setTheme(isDark() ? DARK : LIGHT, false);
        }

        btn.removeAttribute('aria-haspopup');
        btn.removeAttribute('aria-expanded');
        btn.removeAttribute('aria-controls');
        btn.setAttribute('role', 'switch');
        btn.style.touchAction = 'manipulation';
        btn.style.webkitTapHighlightColor = 'transparent';

        btn.addEventListener('click', function (e) {
            e.preventDefault();
            e.stopPropagation();
            setTheme(isDark() ? LIGHT : DARK, true);
            updateButton(btn);
        });

        updateButton(btn);

        // Keep switch icon/ARIA synced if mdBook updates <html> class externally.
        new MutationObserver(function () {
            updateButton(btn);
        }).observe(document.documentElement, {
            attributes: true,
            attributeFilter: ['class']
        });
    }

    function setupPrintOverride() {
        var icon = document.getElementById('print-button');
        if (!icon) return;

        var link = icon.closest ? icon.closest('a') : icon.parentElement;
        if (!link || link.tagName !== 'A') return;

        link.addEventListener('click', function (e) {
            e.preventDefault();
            window.print();
        });

        link.setAttribute('title', 'Print this page');
        link.setAttribute('aria-label', 'Print this page');
    }

    function wrapTables() {
        var tables = document.querySelectorAll('.content table');
        for (var i = 0; i < tables.length; i++) {
            var table = tables[i];
            if (table.parentElement &&
                table.parentElement.classList.contains('table-wrapper')) continue;

            var wrapper = document.createElement('div');
            wrapper.className = 'table-wrapper';
            wrapper.setAttribute('tabindex', '0');
            wrapper.setAttribute('role', 'region');
            wrapper.setAttribute('aria-label', 'Scrollable data table');
            table.parentNode.insertBefore(wrapper, table);
            wrapper.appendChild(table);
        }
    }

    function init() {
        setupThemeToggle();
        setupPrintOverride();
        wrapTables();
    }

    if (document.readyState === 'loading') {
        document.addEventListener('DOMContentLoaded', init);
    } else {
        init();
    }
})();
