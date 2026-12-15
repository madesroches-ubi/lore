# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""Smoke test: staging an unmergeable file takes its lock, and a second user's stage of
the file is refused until the first user pushes and the second syncs."""

import pytest
from error_types import LoreException
from lore_server import allocate_free_port, generate_server_config, lore_local_server

from lore import Lore


@pytest.fixture(scope="module")
def unsigned_identity_remote_url(
    request, tmp_path_factory, lore_server_executable_path
):
    shared_port = allocate_free_port()
    ports = {
        "quic": shared_port,
        "grpc": shared_port,
        "http": allocate_free_port(),
        "internal": allocate_free_port(),
    }
    server_root, server_env = generate_server_config(request, tmp_path_factory, ports)
    server_env["LORE__SERVER__TRUST_UNSIGNED_IDENTITY"] = "true"
    server = lore_local_server(server_root, server_env, lore_server_executable_path)
    next(server)
    yield f"lore://127.0.0.1:{ports['quic']}/"
    next(server, None)


@pytest.mark.smoke
def test_staging_an_unmergeable_file_takes_its_lock(
    new_lore_repo, unsigned_identity_remote_url
):
    alice: Lore = new_lore_repo("StageLocks", remote_url=unsigned_identity_remote_url)
    alice.write_commit_push(None, {"a.bin": "one", "b.txt": "text"})
    alice.repository_metadata_set(["unmergeable", "bin"], identity="alice")
    bob = alice.clone()

    # Alice's stage takes the lock; a file that isn't unmergeable takes none.
    alice.write_files({"a.bin": "two", "b.txt": "text two"})
    alice.stage("a.bin", identity="alice")
    alice.stage("b.txt", identity="alice")
    assert alice.lock_status("a.bin", identity="alice")[0].owner == "alice"
    assert not alice.lock_status("b.txt", identity="alice")

    # Bob can't stage the file while Alice holds it, and the failure leaves no lock of his.
    bob.write_files({"a.bin": "three"})
    with pytest.raises(LoreException):
        bob.stage("a.bin", identity="bob")
    assert alice.lock_status("a.bin", identity="bob")[0].owner == "alice"

    # The push releases Alice's lock.
    alice.commit(identity="alice")
    alice.push(identity="alice")
    assert not alice.lock_status("a.bin", identity="alice")

    # Bob is behind the branch on the file, so his stage is refused until he syncs.
    with pytest.raises(LoreException):
        bob.stage("a.bin", identity="bob")
    assert not bob.lock_status("a.bin", identity="bob")
    bob.sync(reset=True, identity="bob")
    bob.write_files({"a.bin": "three"})
    bob.stage("a.bin", identity="bob")
    assert bob.lock_status("a.bin", identity="bob")[0].owner == "bob"

    # Unstaging a file that is still modified on disk keeps its lock; resetting it releases the lock.
    bob.unstage("a.bin", identity="bob")
    assert bob.lock_status("a.bin", identity="bob")[0].owner == "bob"
    bob.reset("a.bin", identity="bob")
    assert not bob.lock_status("a.bin", identity="bob")


@pytest.mark.smoke
def test_a_link_pin_bump_replacing_a_file_with_a_directory_pushes_and_locks_nothing(
    new_lore_repo, unsigned_identity_remote_url
):
    """Files inside a link take no lock, and a pin bump that replaces a linked file with a
    directory pushes."""
    parent: Lore = new_lore_repo("StageLocksParent", remote_url=unsigned_identity_remote_url)
    parent.write_commit_push(None, {"own.txt": "own"})
    parent.repository_metadata_set(["unmergeable", "txt"], identity="alice")
    linked: Lore = new_lore_repo("StageLocksLinked", remote_url=unsigned_identity_remote_url)
    linked.write_commit_push(None, {"keep.txt": "keep", "x": "file"})
    first_pin = linked.branch_info().local_latest
    parent.link_add("vendor/lib", linked.get_id(), "/", pin=first_pin, identity="alice")
    parent.commit(identity="alice")
    parent.push(identity="alice")

    linked.remove_file("x")
    linked.write_files({"x/inner.txt": "inner"})
    linked.stage(scan=True)
    linked.commit("Replace x with a directory")
    linked.push()
    parent.link_update(
        "vendor/lib", pin=linked.branch_info().local_latest, identity="alice"
    )
    parent.commit(identity="alice")
    parent.push(identity="alice")

    assert parent.branch_info().local_latest == parent.branch_info().remote_latest
    held = [lock.file for lock in parent.lock_query(identity="alice")]
    assert not [file for file in held if "vendor" in file], held
