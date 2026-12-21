"""Verify Compose configuration without building images or starting containers."""

from ipaddress import ip_address
import json
import os
from pathlib import Path
import subprocess


def service(**overrides):
    env = {key: value for key, value in os.environ.items()
           if key not in {"DOMAIN_FILTER", "WEBHOOK_HOST", "WEBHOOK_PORT", "WEBHOOK_EXTERNAL_PORT"}}
    env.update(NJALLA_API_TOKEN="fixture", **overrides)
    compose = Path(__file__).resolve().parents[1] / "docker-compose.yml"
    output = subprocess.check_output(
        ["docker", "compose", "--env-file", os.devnull, "-f", str(compose), "config", "--format", "json"],
        env=env,
    )
    return json.loads(output)["services"]["njalla-webhook"]


def check_listener(config, host, port, published):
    assert config["environment"]["WEBHOOK_HOST"] == host
    assert config["environment"]["WEBHOOK_PORT"] == str(port)
    binding, = config["ports"]
    assert ip_address(binding["host_ip"]).is_loopback
    assert binding["target"] == port
    assert binding["published"] == str(published)
    assert config["read_only"]
    assert "ALL" in config["cap_drop"]
    assert "no-new-privileges:true" in config["security_opt"]


default = service()
# The webhook manages all Njalla account domains with either an unset or empty filter.
assert default["environment"].get("DOMAIN_FILTER") is None
assert service(DOMAIN_FILTER="")["environment"]["DOMAIN_FILTER"] == ""
check_listener(default, "all", 8888, 8888)

custom = service(DOMAIN_FILTER="example.test", WEBHOOK_HOST="loopback",
                 WEBHOOK_PORT="8081", WEBHOOK_EXTERNAL_PORT="9081")
assert custom["environment"]["DOMAIN_FILTER"] == "example.test"
check_listener(custom, "loopback", 8081, 9081)
