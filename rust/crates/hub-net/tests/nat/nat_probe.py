#!/usr/bin/env python3
import argparse
import json
import socket
import time
from pathlib import Path


def endpoint(value: str):
    host, port = value.rsplit(':', 1)
    return host, int(port)


def observe(args):
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.bind(endpoint(args.bind))
    records = []
    while len(records) < args.count:
        data, source = sock.recvfrom(65535)
        token = data.decode('utf-8', 'strict')
        record = {'token': token, 'source_host': source[0], 'source_port': source[1]}
        records.append(record)
        sock.sendto(json.dumps(record, separators=(',', ':')).encode(), source)
    Path(args.out).write_text(json.dumps(records))


def asked(sock, token, target, timeout):
    # The observer may still be starting.
    deadline = time.monotonic() + timeout
    while True:
        try:
            sock.sendto(token.encode(), target)
            answer = json.loads(sock.recvfrom(65535)[0])
            if answer['token'] == token:
                return answer
        except (TimeoutError, ConnectionRefusedError):
            if time.monotonic() > deadline:
                raise


def client(args):
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.bind(endpoint(args.bind))
    sock.settimeout(0.3)
    observed = []
    for index, target in enumerate(args.target):
        token = f'probe-{index}-{time.time_ns()}'
        observed.append(asked(sock, token, endpoint(target), args.timeout))
    Path(args.map_out).write_text(json.dumps({'observed': observed}))
    deadline = time.monotonic() + args.unsolicited_wait
    unsolicited = False
    while time.monotonic() < deadline:
        sock.settimeout(max(0.05, deadline - time.monotonic()))
        try:
            payload, _ = sock.recvfrom(65535)
        except socket.timeout:
            break
        if payload == b'UNSOLICITED':
            unsolicited = True
            break
    Path(args.out).write_text(json.dumps({'observed': observed, 'unsolicited_received': unsolicited}))


def send(args):
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.bind(endpoint(args.bind))
    sock.sendto(args.message.encode(), endpoint(args.target))


def main():
    parser = argparse.ArgumentParser()
    sub = parser.add_subparsers(dest='command', required=True)

    observer = sub.add_parser('observe')
    observer.add_argument('--bind', required=True)
    observer.add_argument('--count', type=int, default=1)
    observer.add_argument('--out', required=True)
    observer.set_defaults(func=observe)

    probe = sub.add_parser('client')
    probe.add_argument('--bind', required=True)
    probe.add_argument('--target', action='append', required=True)
    probe.add_argument('--map-out', required=True)
    probe.add_argument('--out', required=True)
    probe.add_argument('--timeout', type=float, default=5)
    probe.add_argument('--unsolicited-wait', type=float, default=3)
    probe.set_defaults(func=client)

    sender = sub.add_parser('send')
    sender.add_argument('--bind', required=True)
    sender.add_argument('--target', required=True)
    sender.add_argument('--message', default='UNSOLICITED')
    sender.set_defaults(func=send)

    args = parser.parse_args()
    args.func(args)


if __name__ == '__main__':
    main()
