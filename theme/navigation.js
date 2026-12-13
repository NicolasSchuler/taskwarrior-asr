(() => {
    // mdBook uses a label and hidden checkbox for the no-JavaScript sidebar.
    // Give keyboard users a native button, keeping mdBook's show/hide behavior.
    const toggle = document.getElementById("mdbook-sidebar-toggle");
    const checkbox = toggle instanceof HTMLLabelElement ? toggle.control : null;
    if (toggle && checkbox instanceof HTMLInputElement) {
        const button = document.createElement("button");
        button.type = "button";
        button.className = toggle.className;
        button.title = toggle.title;
        button.setAttribute("aria-label", toggle.title);
        button.setAttribute("aria-controls", "mdbook-sidebar");
        button.append(...toggle.childNodes);
        toggle.hidden = true;
        toggle.after(button);
        const sync = () => button.setAttribute("aria-expanded", String(checkbox.checked));
        sync();
        checkbox.addEventListener("change", sync);
        button.addEventListener("click", () => toggle.click());
    }
    document.getElementById("mdbook-menu-bar")?.setAttribute("role", "banner");

    // Name the search control even after its placeholder disappears. Announce the
    // result count and let each dynamic excerpt speak for itself.
    const search = document.getElementById("mdbook-search-wrapper");
    const results = document.getElementById("mdbook-searchresults");
    const field = document.getElementById("mdbook-searchbar");
    const count = document.getElementById("mdbook-searchresults-header");
    if (search && results && field && count) {
        search.setAttribute("role", "search");
        field.setAttribute("aria-label", "Search the taskvoice guides");
        field.setAttribute("aria-describedby", count.id);
        count.setAttribute("role", "status");

        const removeGenericLabels = () => {
            for (const excerpt of results.querySelectorAll("span.teaser[aria-label]")) {
                excerpt.removeAttribute("aria-label");
            }
        };
        removeGenericLabels();
        new MutationObserver(removeGenericLabels).observe(results, { childList: true });
    }
})();
