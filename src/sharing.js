// <account-sharing>: who can use the signed-in person's data in this app and
// whose they can use, with asking, answering and ending it. Served by
// homelab-rs at /auth/sharing.js, so every app has the same one.
//
//   <account-sharing></account-sharing>           all of it, for a settings page
//   <account-sharing requests></account-sharing>  only what needs an answer, or
//                                                 is one they have not seen
//
// It uses the page's own styles: buttons get the classes in its `button` and
// `quiet` attributes, and everything else a class starting `sharing-`. It is
// empty, and :empty in CSS, when there is nothing to show. It fires
// `sharingchange` on document after any change, with `detail` saying which:
// "ask", "accept" or "end". What the person can open changes on the last two.
(() => {
  const tag = "account-sharing";
  if (customElements.get(tag)) return;

  const make = (name, props = {}, ...children) => {
    const el = Object.assign(document.createElement(name), props);
    el.append(...children);
    return el;
  };

  const describe = ({ state, give, fresh, person: { name }, label }) => {
    if (fresh) {
      return give ? `${name} said yes to being your ${label}` : `${name} said yes: you're their ${label}`;
    }
    if (state === "on") return give ? `${name} is your ${label}` : `You're ${name}'s ${label}`;
    if (state === "asked") {
      return give
        ? `Waiting for ${name} to be your ${label}`
        : `Waiting for ${name} to let you be their ${label}`;
    }
    return give ? `${name} wants to be your ${label}` : `${name} wants you to be their ${label}`;
  };

  let asking = null;
  // Shared by every element on the page, which load at once.
  const load = () =>
    (asking ??= fetch("/auth/sharing", { cache: "no-store" })
      .then((res) => (res.ok ? res.json() : null))
      .catch(() => null)
      .finally(() => (asking = null)));

  const refresh = async () => {
    const data = await load();
    for (const el of document.querySelectorAll(tag)) el.show(data);
  };

  class Sharing extends HTMLElement {
    connectedCallback() {
      refresh();
    }

    show(data) {
      // Offline, signed out, or accounts is down. What is there stays: it is
      // more use than nothing, and a stale button is refused.
      if (!data) return;
      this.data = data;
      this.render();
    }

    render(problem = "") {
      const { roles, people, sharing, site } = this.data;
      const labels = new Map(roles.map((r) => [r.role, r.label]));
      const lines = sharing.map((s) => ({ ...s, label: labels.get(s.role) ?? s.role }));
      const onlyRequests = this.hasAttribute("requests");
      const shown = onlyRequests
        ? lines.filter((l) => l.fresh || l.state === "asking")
        : lines.map((l) => ({ ...l, fresh: false }));
      const parts = [];
      if (shown.length) {
        parts.push(make("ul", { className: "sharing-list" }, ...shown.map((l) => this.line(l))));
      }
      if (!onlyRequests && roles.length) {
        const form = this.form(roles, people, sharing);
        if (form) parts.push(form);
        if (!people.length) parts.push(make("p", { textContent: "To share with someone, connect with them first." }));
        parts.push(
          make(
            "p",
            { className: "sharing-connect" },
            make("a", { href: site, textContent: "Connect with someone new" }),
          ),
        );
      }
      if (problem) {
        const p = make("p", { className: "sharing-problem", textContent: problem });
        p.setAttribute("role", "alert");
        parts.push(p);
      }
      this.replaceChildren(...parts);
    }

    line(l) {
      const text = describe(l);
      const buttons = (l.fresh ? [["OK", "seen"]] : {
        on: [[l.give ? "Remove" : "Leave", "end"]],
        asked: [["Cancel", "end"]],
        asking: [["Accept", "accept"], ["Decline", "end"]],
      }[l.state]).map(([label, how]) => {
        const button = this.button(label, how !== "accept");
        button.setAttribute("aria-label", `${label}: ${text}`);
        button.onclick = () => this.send(how, { id: l.id }, button);
        return button;
      });
      return make(
        "li",
        {},
        make("span", { textContent: text }),
        make("span", { className: "sharing-buttons" }, ...buttons),
      );
    }

    // Offers only what is neither shared nor waiting for an answer, so nobody
    // is listed whom there is nothing left to ask. Null when that is everyone.
    form(roles, people, sharing) {
      const has = (id, role, give) =>
        sharing.some((s) => s.person.id === id && s.role === role && s.give === give);
      const left = new Map();
      for (const { id } of people) {
        const asks = roles
          .flatMap((r) => [
            [`to be my ${r.label}`, r.role, true],
            [`to let me be their ${r.label}`, r.role, false],
          ])
          .filter(([, role, give]) => !has(id, role, give));
        if (asks.length) left.set(id, asks);
      }
      if (!left.size) return null;
      const who = make(
        "select",
        {},
        ...people.filter((p) => left.has(p.id)).map((p) => new Option(p.name, p.id)),
      );
      who.setAttribute("aria-label", "Who to ask");
      const what = make("select");
      what.setAttribute("aria-label", "What to ask");
      who.onchange = () => {
        const asks = left.get(who.value);
        what.replaceChildren(
          ...asks.map(([text, role, give]) => new Option(text, JSON.stringify({ role, give }))),
        );
      };
      who.onchange();
      const button = this.button("Ask", false);
      button.type = "submit";
      const form = make("form", { className: "sharing-ask" }, who, what, button);
      form.onsubmit = (e) => {
        e.preventDefault();
        this.send("ask", { account: who.value, ...JSON.parse(what.value) }, button);
      };
      return form;
    }

    button(label, quiet) {
      const className = this.getAttribute(quiet ? "quiet" : "button") ?? "";
      return make("button", { type: "button", textContent: label, className });
    }

    async send(how, body, button) {
      button.disabled = true;
      let problem = "";
      try {
        const res = await fetch(`/auth/sharing/${how}`, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify(body),
        });
        if (res.status === 401) problem = "You've been signed out. Sign in and try again.";
        else if (res.status === 409) problem = "That had already changed. This is how it is now.";
        else if (!res.ok) problem = "That didn't work. Try again in a minute.";
      } catch {
        problem = "You seem to be offline.";
      }
      await refresh();
      if (problem) {
        button.disabled = false;
        this.render(problem);
        return;
      }
      // Having read something changes nothing for the page.
      if (how === "seen") return;
      document.dispatchEvent(new CustomEvent("sharingchange", { detail: how }));
    }
  }

  customElements.define(tag, Sharing);
})();
