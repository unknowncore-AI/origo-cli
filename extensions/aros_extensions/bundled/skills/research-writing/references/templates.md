# Templates

For a formal paper, report or book the default output is an editable LaTeX
project and a compiled PDF.

- `templates/template_<work>_<language>.tex`: work is `paper`, `report`, `book`
  or `supplementary`; language is `zh` or `en`.
- `templates/nature_final/`: compact layouts, bilingual sources, rendered
  examples and `sn-nature.bst`.
- `templates/submission_style/`: submission layouts, bilingual sources and
  bibliography files.

Read the selected template's sections and guidance before copying it into the
manuscript directory. Keep the source, bibliography, figures and build command
together.

- Replace all sample content. The guidance text under each heading describes
  the role of that section; it is not text for the document.
- Use section titles that name the actual argument, and adapt the headings and
  their weight to the work. The report template's sections follow the default
  order: background and question, main idea and contribution, theory and
  methods, simulations and experiments, results and discussion, conclusions
  and use, appendices.
- Fill optional cover metadata only from information supplied for the document;
  leave it empty otherwise.
- Let LaTeX number sections and referenced equations. Define symbols where they
  first appear, keep inline equations inside sentences, and use display
  environments for derivations that need their own lines.
- Use the template's LuaLaTeX or XeLaTeX engine. The `research-tex` preparation
  preset supplies the compiler, bibliography tools and fonts on demand;
  `scripts/build_manuscript.py` keeps build records separate and copies the
  finished PDF to the requested output. Fonts, bibliography tools and renderers
  are needed for this output route, not for writing.

The templates are layout resources. They are not results and not a statement of
any journal's current requirements; follow the venue's own rules when
submitting.
