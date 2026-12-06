import tomllib

import pytest
import service_template
from liquid.exceptions import UndefinedVariableError


def test_the_manifest_renders_with_the_project_names_and_placeholder_defaults():
    manifest = tomllib.loads(
        service_template.render((service_template.ROOT / service_template.TEMPLATE / "Cargo.toml.liquid").read_text())
    )
    assert manifest["package"]["name"] == service_template.PROJECT_NAME
    assert "aster_forge_panic" in manifest["workspace"]["dependencies"]


def test_rust_sources_render_their_crate_names():
    source = 'use {{crate_name}}_migration::run; const PORT: &str = "{{server_port}}";'
    assert service_template.render(source) == 'use ci_service_migration::run; const PORT: &str = "3000";'


def test_an_unknown_variable_fails():
    with pytest.raises(UndefinedVariableError):
        service_template.render("{{ not_a_placeholder }}")
