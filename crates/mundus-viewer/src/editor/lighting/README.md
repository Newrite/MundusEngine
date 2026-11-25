# Editor lighting validation

[proof.rs](proof.rs) drives the public editor action and waits for render
observations before recording a profile or authored-sun transition. The route
uses the same profile application and save paths as the interactive
[lighting panel](../lighting.rs).
