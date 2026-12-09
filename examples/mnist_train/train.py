"""Train a small CNN on MNIST.

    uv run train.py

The helpers (data, model, one epoch of training or evaluation) can also be
imported on their own.
"""

from pathlib import Path

import torch
from torch import nn
from torch.nn import functional as F
from torch.utils.data import DataLoader
from torchvision import datasets, transforms

DATA_DIR = Path(__file__).parent / "data"

# The mean and standard deviation of MNIST's training pixels.
MNIST_MEAN = 0.1307
MNIST_STD = 0.3081


def pick_device():
    """The fastest device here: CUDA, then Apple's MPS, then the CPU."""
    if torch.cuda.is_available():
        return torch.device("cuda")
    if torch.backends.mps.is_available():
        return torch.device("mps")
    return torch.device("cpu")


def get_loaders(batch_size=64, test_batch_size=1000, data_dir=DATA_DIR, num_workers=0):
    """Train and test loaders for MNIST, downloading it to data_dir on first use."""
    transform = transforms.Compose(
        [transforms.ToTensor(), transforms.Normalize((MNIST_MEAN,), (MNIST_STD,))]
    )
    train_set = datasets.MNIST(data_dir, train=True, download=True, transform=transform)
    test_set = datasets.MNIST(data_dir, train=False, download=True, transform=transform)
    train_loader = DataLoader(
        train_set, batch_size=batch_size, shuffle=True, num_workers=num_workers
    )
    test_loader = DataLoader(test_set, batch_size=test_batch_size, num_workers=num_workers)
    return train_loader, test_loader


class Net(nn.Module):
    """A small convolutional network: two conv layers, then two linear ones."""

    def __init__(self):
        super().__init__()
        self.conv1 = nn.Conv2d(1, 32, 3)
        self.conv2 = nn.Conv2d(32, 64, 3)
        self.dropout1 = nn.Dropout(0.25)
        self.dropout2 = nn.Dropout(0.5)
        self.fc1 = nn.Linear(9216, 128)
        self.fc2 = nn.Linear(128, 10)

    def forward(self, x):
        x = F.relu(self.conv1(x))
        x = F.relu(self.conv2(x))
        x = F.max_pool2d(x, 2)
        x = self.dropout1(x)
        x = torch.flatten(x, 1)
        x = F.relu(self.fc1(x))
        x = self.dropout2(x)
        return self.fc2(x)


def build(lr=1e-3, device=None):
    """A fresh model on device, and an Adam optimizer for it."""
    device = device or pick_device()
    model = Net().to(device)
    optimizer = torch.optim.Adam(model.parameters(), lr=lr)
    return model, optimizer


def train_epoch(model, loader, optimizer, device):
    """Train for one pass over loader; returns the mean loss."""
    model.train()
    total_loss = 0.0
    for images, labels in loader:
        images, labels = images.to(device), labels.to(device)
        optimizer.zero_grad()
        loss = F.cross_entropy(model(images), labels)
        loss.backward()
        optimizer.step()
        total_loss += loss.item() * len(images)
    return total_loss / len(loader.dataset)


@torch.no_grad()
def evaluate(model, loader, device):
    """Score model on loader; returns (mean loss, accuracy)."""
    model.eval()
    total_loss = 0.0
    correct = 0
    for images, labels in loader:
        images, labels = images.to(device), labels.to(device)
        logits = model(images)
        total_loss += F.cross_entropy(logits, labels, reduction="sum").item()
        correct += (logits.argmax(dim=1) == labels).sum().item()
    n = len(loader.dataset)
    return total_loss / n, correct / n


def main(epochs=3):
    """Train a fresh model for epochs, printing each epoch's scores."""
    device = pick_device()
    train_loader, test_loader = get_loaders()
    model, optimizer = build(device=device)
    print(f"Training on {device}")

    for epoch in range(epochs):
        train_loss = train_epoch(model, train_loader, optimizer, device)
        test_loss, accuracy = evaluate(model, test_loader, device)
        print(
            f"epoch {epoch + 1}/{epochs}: train loss {train_loss:.4f}, "
            f"test loss {test_loss:.4f}, accuracy {accuracy:.2%}"
        )


if __name__ == "__main__":
    main()
