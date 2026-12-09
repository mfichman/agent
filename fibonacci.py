import argparse


def fibonacci(count):
    a, b = 0, 1
    for _ in range(count):
        yield a
        a, b = b, a + b


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description="Print Fibonacci numbers starting at 0.")
    parser.add_argument("count", type=int, nargs="?", default=10)
    args = parser.parse_args()
    if args.count < 0:
        parser.error("count must be nonnegative")
    print(*fibonacci(args.count))
