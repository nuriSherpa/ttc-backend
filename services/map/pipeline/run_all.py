import importlib, time

STEPS = ['addresses_toronto', 'addresses_durham', 'addresses_york', 'addresses_brampton',
         'addresses_milton', 'addresses_nar', 'addresses_merge']


def main():
    for name in STEPS:
        t = time.time()
        print('=== ' + name + ' ===', flush=True)
        importlib.import_module('pipeline.' + name).main()
        print('done ' + name + ' in ' + str(round(time.time() - t)) + 's', flush=True)
    print('ALL DONE')


if __name__ == '__main__':
    main()
