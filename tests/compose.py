"""Verify Compose configuration without building images or starting containers."""

from ipaddress import ip_address
import json
import os
from pathlib import Path
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[1]
LISTENER_ENV = {
    "WEBHOOK_HOST", "WEBHOOK_PORT", "WEBHOOK_EXTERNAL_PORT",
    "WEBHOOK_HEALTH_HOST", "WEBHOOK_HEALTH_PORT",
}


def service(**overrides):
    env = {key: value for key, value in os.environ.items()
           if key not in LISTENER_ENV | {"DOMAIN_FILTER"}}
    env.update(NJALLA_API_TOKEN="fixture", **overrides)
    compose = ROOT / "docker-compose.yml"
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


def check_probe(config, url):
    assert config["healthcheck"]["test"] == ["CMD", "/bin/njalla-webhook-healthcheck"]
    # Run the image's probe script against the rendered environment and capture the URL.
    with tempfile.TemporaryDirectory() as directory:
        wget = Path(directory) / "wget"
        wget.write_text('#!/bin/sh\nfor arg do :; done\nprintf "%s\\n" "$arg"\n')
        wget.chmod(0o755)
        env = {key: value for key, value in config["environment"].items()
               if key in LISTENER_ENV and value is not None}
        env["PATH"] = directory
        result = subprocess.check_output(
            ["/bin/sh", str(ROOT / "healthcheck.sh")], env=env, text=True,
        )
        assert result.strip() == url


default = service()
# The webhook manages all Njalla account domains with either an unset or empty filter.
assert default["environment"].get("DOMAIN_FILTER") is None
assert service(DOMAIN_FILTER="")["environment"]["DOMAIN_FILTER"] == ""
check_listener(default, "all", 8888, 8888)
check_probe(default, "http://127.0.0.1:8888/healthz")

custom = service(DOMAIN_FILTER="example.test", WEBHOOK_HOST="loopback",
                 WEBHOOK_PORT="8081", WEBHOOK_EXTERNAL_PORT="9081")
assert custom["environment"]["DOMAIN_FILTER"] == "example.test"
check_listener(custom, "loopback", 8081, 9081)
check_probe(custom, "http://127.0.0.1:8081/healthz")

separate = service(WEBHOOK_HOST="::1", WEBHOOK_PORT="8081", WEBHOOK_HEALTH_PORT="8082",
                   WEBHOOK_HEALTH_HOST="loopback")
check_listener(separate, "::1", 8081, 8888)
check_probe(separate, "http://127.0.0.1:8082/healthz")
check_probe(service(WEBHOOK_HOST="::", WEBHOOK_HEALTH_PORT="8082"),
            "http://[::1]:8082/healthz")
