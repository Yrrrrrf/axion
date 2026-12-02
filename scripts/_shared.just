PROJECT := "axion"
export HARNESS_JUSTFILE := justfile()

[default]
[doc('List available recipes with groups, arguments, and descriptions')]
[group('meta')]
list:
    @^just --justfile $env.HARNESS_JUSTFILE --list --unsorted

[doc('Choose a recipe interactively and execute it')]
[group('meta')]
menu:
    @^just --justfile $env.HARNESS_JUSTFILE --choose
