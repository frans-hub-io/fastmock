(function () {
  var key = new URL("../../", window.location.href).pathname + ".__palette";
  var palettes = [
    { index: 0, color: { media: "", scheme: "slate", primary: "custom", accent: "custom" } },
    { index: 1, color: { media: "", scheme: "default", primary: "custom", accent: "custom" } },
  ];

  function stored() {
    try {
      var value = JSON.parse(window.localStorage.getItem(key));
      return value && value.color && value.color.scheme === "default" ? "light" : "dark";
    } catch (e) {
      return "dark";
    }
  }

  function apply(scheme) {
    var root = document.documentElement;
    root.classList.toggle("dark-mode", scheme === "dark");
    root.setAttribute("data-theme", scheme);
    var button = document.getElementById("fm-scheme");
    if (button) {
      var next = scheme === "dark" ? "light" : "dark";
      button.textContent = next === "light" ? "Light mode" : "Dark mode";
      button.setAttribute("aria-label", "Switch to " + next + " mode");
    }
  }

  apply(stored());

  window.addEventListener("DOMContentLoaded", function () {
    apply(stored());
    var button = document.getElementById("fm-scheme");
    if (!button) return;
    button.addEventListener("click", function () {
      var scheme = document.documentElement.classList.contains("dark-mode") ? "light" : "dark";
      try {
        window.localStorage.setItem(key, JSON.stringify(palettes[scheme === "dark" ? 0 : 1]));
      } catch (e) {}
      apply(scheme);
    });
  });
})();
